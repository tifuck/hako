#!/usr/bin/env python3
import base64
import contextlib
import datetime
import json
import math
import os
import select
import signal
import subprocess
import time


CODEX_BIN = os.environ.get(
    "CODEX_BIN", os.path.expanduser("~/.local/bin/codex")
)
REQUEST_TIMEOUT_SECONDS = 10
MAX_LINE_BYTES = 1024 * 1024
MAX_IGNORED_FRAMES = 256
NO_FRAME = object()
# Explicit free/unpaid plan labels from account/rateLimits/read.
# Missing planType is *not* treated as free (not a clear signal).
UNPAID_PLAN_TYPES = frozenset({
    "free",
    "free_plan",
    "chatgpt_free",
    "none",
    "unpaid",
    "expired",
    "inactive",
})
CHATGPT_AUTH_CLAIM = "https://api.openai.com/auth"


class ProtocolError(Exception):
    pass


class ServerError(ProtocolError):
    pass


class SchemaError(Exception):
    pass


def failure(status, reason):
    return {
        "status": status,
        "reason": reason,
        "available": False,
        "display_percent": None,
    }


def send(process, message):
    payload = (
        json.dumps(message, separators=(",", ":"), allow_nan=False) + "\n"
    ).encode("utf-8")
    view = memoryview(payload)
    while view:
        written = os.write(process.stdin.fileno(), view)
        if written <= 0:
            raise BrokenPipeError("Codex App Server input closed")
        view = view[written:]


def reject_json_constant(value):
    raise ValueError(f"Invalid JSON constant: {value}")


class JsonLineReader:
    def __init__(self, file_descriptor):
        self._file_descriptor = file_descriptor
        self._pending = bytearray()
        self._ignored_frames = 0

    def _ignore_frame(self):
        self._ignored_frames += 1
        if self._ignored_frames > MAX_IGNORED_FRAMES:
            raise ProtocolError("Too many unrelated App Server frames")

    def _read_message(self):
        newline = self._pending.find(b"\n")
        if newline < 0:
            return NO_FRAME

        line = bytes(self._pending[:newline])
        del self._pending[:newline + 1]
        if len(line) > MAX_LINE_BYTES:
            raise ProtocolError("App Server frame exceeded the size limit")
        if not line.strip():
            self._ignore_frame()
            return False

        try:
            return json.loads(
                line.decode("utf-8"), parse_constant=reject_json_constant
            )
        except (UnicodeDecodeError, json.JSONDecodeError, ValueError):
            self._ignore_frame()
            return False

    def receive(self, response_id, deadline):
        while True:
            message = self._read_message()
            if message is False:
                continue
            if message is not NO_FRAME:
                if not isinstance(message, dict):
                    self._ignore_frame()
                    continue
                message_id = message.get("id")
                if (
                    isinstance(message_id, bool)
                    or not isinstance(message_id, int)
                    or message_id != response_id
                    or "method" in message
                ):
                    self._ignore_frame()
                    continue

                has_result = "result" in message
                has_error = "error" in message
                if has_result == has_error:
                    raise ProtocolError("Invalid App Server response envelope")
                if has_error:
                    raise ServerError("Codex App Server returned an error")
                return message["result"]

            if len(self._pending) > MAX_LINE_BYTES:
                raise ProtocolError("App Server frame exceeded the size limit")

            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("Codex App Server response timed out")
            try:
                readable, _, _ = select.select(
                    [self._file_descriptor], [], [], remaining
                )
            except InterruptedError:
                continue
            if not readable:
                raise TimeoutError("Codex App Server response timed out")

            chunk = os.read(self._file_descriptor, 65536)
            if not chunk:
                raise ProtocolError("Codex App Server closed before responding")
            self._pending.extend(chunk)


def is_finite_number(value):
    return (
        isinstance(value, (int, float))
        and not isinstance(value, bool)
        and math.isfinite(value)
    )


def iso_timestamp(epoch_seconds):
    if not is_finite_number(epoch_seconds) or epoch_seconds < 0:
        return None
    try:
        return datetime.datetime.fromtimestamp(
            epoch_seconds, datetime.timezone.utc
        ).isoformat()
    except (OverflowError, OSError, ValueError):
        return None


def clean_window(window):
    if not isinstance(window, dict):
        return None

    percent = window.get("usedPercent")
    if not is_finite_number(percent) or not 0 <= percent <= 100:
        return None

    duration = window.get("windowDurationMins")
    if (
        isinstance(duration, bool)
        or not isinstance(duration, int)
        or duration <= 0
    ):
        duration = None

    return {
        "percent": percent,
        "window_minutes": duration,
        "reset_at": iso_timestamp(window.get("resetsAt")),
    }


def optional_string(value):
    if isinstance(value, str) and 0 < len(value) <= 512:
        return value
    return None


def is_unpaid_plan(plan_type):
    """Return True only for clear free/unpaid plan labels."""
    if not isinstance(plan_type, str):
        return False
    normalized = plan_type.strip().lower()
    if not normalized:
        return False
    if normalized in UNPAID_PLAN_TYPES:
        return True
    # e.g. free_user, free-tier
    return normalized.startswith("free")


def decode_jwt_payload(token):
    if not isinstance(token, str):
        return None
    parts = token.split(".")
    if len(parts) < 2 or not parts[1]:
        return None
    padded = parts[1] + ("=" * (-len(parts[1]) % 4))
    try:
        raw = base64.urlsafe_b64decode(padded.encode("ascii"))
        payload = json.loads(raw, parse_constant=reject_json_constant)
    except (ValueError, json.JSONDecodeError, UnicodeError):
        return None
    return payload if isinstance(payload, dict) else None


def parse_iso_datetime(value):
    if not isinstance(value, str) or not value or len(value) > 64:
        return None
    text = value[:-1] + "+00:00" if value.endswith("Z") else value
    try:
        parsed = datetime.datetime.fromisoformat(text)
    except ValueError:
        return None
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=datetime.timezone.utc)
    return parsed.astimezone(datetime.timezone.utc)


def no_subscription_payload(plan_type=None):
    label = (
        plan_type.strip()[:512]
        if isinstance(plan_type, str) and plan_type.strip()
        else "expired"
    )
    return {
        "status": "unavailable",
        "reason": "no_subscription",
        "available": False,
        "display_percent": None,
        "plan_type": label,
    }


def payload_if_subscription_expired(auth_document, now=None):
    """Hide ChatGPT when the billed period has clearly ended.

    Codex keeps reporting paid planType values such as prolite after Plus
    lapses. The reliable local signal is chatgpt_subscription_active_until
    on the ChatGPT id_token. Missing or unreadable dates are not treated
    as expired.
    """
    if not isinstance(auth_document, dict):
        return None
    tokens = auth_document.get("tokens")
    if not isinstance(tokens, dict):
        return None
    claims = decode_jwt_payload(tokens.get("id_token"))
    if claims is None:
        return None
    auth_claims = claims.get(CHATGPT_AUTH_CLAIM)
    if not isinstance(auth_claims, dict):
        return None
    until = parse_iso_datetime(
        auth_claims.get("chatgpt_subscription_active_until")
    )
    if until is None:
        return None
    current = now or datetime.datetime.now(datetime.timezone.utc)
    if current.tzinfo is None:
        current = current.replace(tzinfo=datetime.timezone.utc)
    else:
        current = current.astimezone(datetime.timezone.utc)
    if current < until:
        return None
    return no_subscription_payload(auth_claims.get("chatgpt_plan_type"))


def read_auth_document(path):
    try:
        with open(path, encoding="utf-8") as handle:
            document = json.load(handle, parse_constant=reject_json_constant)
    except (OSError, ValueError, json.JSONDecodeError, UnicodeError):
        return None
    return document if isinstance(document, dict) else None


def build_payload(result):
    if not isinstance(result, dict):
        raise SchemaError("Rate-limit result is not an object")
    limits = result.get("rateLimits")
    if not isinstance(limits, dict):
        raise SchemaError("Rate-limit payload is missing")

    raw_plan = limits.get("planType")
    if is_unpaid_plan(raw_plan):
        return no_subscription_payload(raw_plan)

    plan_type = optional_string(raw_plan)
    primary = clean_window(limits.get("primary"))
    secondary = clean_window(limits.get("secondary"))
    windows = [window for window in (primary, secondary) if window]
    display = max(
        windows,
        key=lambda window: window.get("window_minutes") or 0,
        default=None,
    )
    if display is None:
        raise SchemaError("No valid rate-limit window is available")
    session = next(
        (window for window in windows if window.get("window_minutes") == 300),
        None,
    )

    additional = []
    additional_limits = result.get("rateLimitsByLimitId")
    if isinstance(additional_limits, dict):
        limit_ids = sorted(
            key for key in additional_limits if isinstance(key, str)
        )
        for limit_id in limit_ids:
            item = additional_limits[limit_id]
            if not isinstance(item, dict) or limit_id == limits.get("limitId"):
                continue
            window = clean_window(item.get("primary")) or clean_window(
                item.get("secondary")
            )
            if not window:
                continue
            name = optional_string(item.get("limitName")) or optional_string(
                limit_id
            )
            if not name:
                continue
            additional.append({
                "name": name,
                **window,
            })
            if len(additional) >= 16:
                break

    return {
        "status": "ok",
        "available": True,
        "display_percent": display["percent"],
        "display_reset_at": display["reset_at"],
        "display_window_minutes": display["window_minutes"],
        "primary": primary,
        "secondary": secondary,
        "session": session,
        "plan_type": plan_type,
        "additional": additional,
    }


def stop_process(process):
    if process is None:
        return
    try:
        with contextlib.suppress(Exception):
            process.stdin.close()
        if process.poll() is not None:
            with contextlib.suppress(Exception):
                process.wait(timeout=0.1)
            return

        with contextlib.suppress(Exception):
            process.wait(timeout=0.1)
            return
        with contextlib.suppress(ProcessLookupError, PermissionError):
            os.killpg(process.pid, signal.SIGTERM)
        try:
            process.wait(timeout=0.5)
            return
        except (subprocess.TimeoutExpired, OSError):
            pass

        with contextlib.suppress(ProcessLookupError, PermissionError):
            os.killpg(process.pid, signal.SIGKILL)
        with contextlib.suppress(Exception):
            process.wait(timeout=0.5)
    finally:
        with contextlib.suppress(Exception):
            process.stdout.close()


def collect_usage(codex_bin=CODEX_BIN, timeout_seconds=REQUEST_TIMEOUT_SECONDS):
    process = None
    try:
        process = subprocess.Popen(
            [codex_bin, "app-server", "--stdio"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            bufsize=0,
            start_new_session=True,
        )
        deadline = time.monotonic() + timeout_seconds
        reader = JsonLineReader(process.stdout.fileno())

        send(process, {
            "method": "initialize",
            "id": 1,
            "params": {
                "clientInfo": {
                    "name": "gnome-ai-usage",
                    "title": "GNOME AI Usage",
                    "version": "1.0.0",
                }
            },
        })
        reader.receive(1, deadline)
        send(process, {"method": "initialized"})
        send(process, {"method": "account/rateLimits/read", "id": 2})
        result = reader.receive(2, deadline)
        return build_payload(result)
    finally:
        stop_process(process)


def emit(payload):
    print(json.dumps(payload, separators=(",", ":"), allow_nan=False))


def main():
    auth_path = os.environ.get(
        "CODEX_AUTH", os.path.expanduser("~/.codex/auth.json")
    )
    if not os.path.isfile(CODEX_BIN) or not os.access(CODEX_BIN, os.X_OK):
        expired = payload_if_subscription_expired(read_auth_document(auth_path))
        if expired is not None:
            emit(expired)
            return
        emit(failure("unavailable", "not_configured"))
        return

    try:
        payload = collect_usage()
    except TimeoutError:
        payload = failure("error", "timeout")
    except ServerError:
        payload = failure("error", "provider_error")
    except SchemaError:
        payload = failure("error", "invalid_response")
    except (ProtocolError, BrokenPipeError, ValueError):
        payload = failure("error", "protocol_error")
    except OSError:
        payload = failure("error", "helper_failed")
    except Exception:
        payload = failure("error", "internal_error")

    # Starting the App Server can refresh a stale ID token after a user renews.
    # Re-read it afterward so an old expiration date cannot mask a new plan.
    expired = payload_if_subscription_expired(read_auth_document(auth_path))
    if expired is not None:
        payload = expired
    emit(payload)


def handle_termination(signum, _frame):
    raise SystemExit(128 + signum)


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, handle_termination)
    main()
