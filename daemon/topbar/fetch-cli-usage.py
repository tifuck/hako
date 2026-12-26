#!/usr/bin/env python3
"""Reads plan usage through each vendor's own CLI.

Usage: fetch-cli-usage.py chatgpt|claude|grok. Prints one JSON payload.
ChatGPT asks `codex app-server`, Claude asks Claude Code's stream-json
control channel (`get_usage`) and Grok asks `grok agent stdio` (ACP,
`_x.ai/billing`). Each CLI uses and refreshes its own login.
"""
import base64
import contextlib
import datetime
import json
import math
import os
import select
import shutil
import signal
import subprocess
import sys
import time


def cli_path(name, fallback):
    override = os.environ.get(name.upper() + "_BIN")
    if override is not None:
        return override
    # GNOME's PATH may not include the CLI's per-user install directory.
    path = shutil.which(name)
    return os.path.abspath(path) if path else os.path.expanduser(fallback)


CODEX_BIN = cli_path("codex", "~/.local/bin/codex")
CLAUDE_BIN = cli_path("claude", "~/.local/bin/claude")
GROK_BIN = cli_path("grok", "~/.grok/bin/grok")
REQUEST_TIMEOUT_SECONDS = 15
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
# Claude Code: no hooks, MCP servers or transcript for a usage read.
CLAUDE_ARGS = [
    "-p",
    "--input-format", "stream-json",
    "--output-format", "stream-json",
    "--verbose",
    "--no-session-persistence",
    "--strict-mcp-config",
    "--settings", '{"disableAllHooks":true}',
]


class ProtocolError(Exception):
    pass


class ServerError(ProtocolError):
    def __init__(self, message, error=None):
        super().__init__(message)
        self.error = error if isinstance(error, dict) else {}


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
            raise BrokenPipeError("CLI input closed")
        view = view[written:]


def reject_json_constant(value):
    raise ValueError(f"Invalid JSON constant: {value}")


class JsonLineReader:
    def __init__(self, file_descriptor):
        self._file_descriptor = file_descriptor
        self._pending = bytearray()
        self._ignored_frames = 0

    def ignore_frame(self):
        self._ignored_frames += 1
        if self._ignored_frames > MAX_IGNORED_FRAMES:
            raise ProtocolError("Too many unrelated CLI frames")

    def _read_message(self):
        newline = self._pending.find(b"\n")
        if newline < 0:
            return NO_FRAME

        line = bytes(self._pending[:newline])
        del self._pending[:newline + 1]
        if len(line) > MAX_LINE_BYTES:
            raise ProtocolError("CLI frame exceeded the size limit")
        if not line.strip():
            self.ignore_frame()
            return False

        try:
            return json.loads(
                line.decode("utf-8"), parse_constant=reject_json_constant
            )
        except (UnicodeDecodeError, json.JSONDecodeError, ValueError):
            self.ignore_frame()
            return False

    def next_object(self, deadline):
        while True:
            message = self._read_message()
            if message is False:
                continue
            if message is not NO_FRAME:
                if isinstance(message, dict):
                    return message
                self.ignore_frame()
                continue

            if len(self._pending) > MAX_LINE_BYTES:
                raise ProtocolError("CLI frame exceeded the size limit")

            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("CLI response timed out")
            try:
                readable, _, _ = select.select(
                    [self._file_descriptor], [], [], remaining
                )
            except InterruptedError:
                continue
            if not readable:
                raise TimeoutError("CLI response timed out")

            chunk = os.read(self._file_descriptor, 65536)
            if not chunk:
                raise ProtocolError("CLI closed before responding")
            self._pending.extend(chunk)

    def receive(self, response_id, deadline):
        """The JSON-RPC response with this id (Codex, Grok)."""
        while True:
            message = self.next_object(deadline)
            message_id = message.get("id")
            if (
                isinstance(message_id, bool)
                or not isinstance(message_id, int)
                or message_id != response_id
                or "method" in message
            ):
                self.ignore_frame()
                continue

            has_result = "result" in message
            has_error = "error" in message
            if has_result == has_error:
                raise ProtocolError("Invalid CLI response envelope")
            if has_error:
                raise ServerError("CLI returned an error", message["error"])
            return message["result"]

    def receive_control(self, request_id, deadline):
        """The stream-json control_response for this request (Claude)."""
        while True:
            message = self.next_object(deadline)
            response = message.get("response")
            if (
                message.get("type") != "control_response"
                or not isinstance(response, dict)
                or response.get("request_id") != request_id
            ):
                self.ignore_frame()
                continue
            if response.get("subtype") != "success":
                raise ServerError("Claude Code returned an error")
            return response.get("response")


def is_finite_number(value):
    return (
        isinstance(value, (int, float))
        and not isinstance(value, bool)
        and math.isfinite(value)
    )


def is_percent(value):
    return is_finite_number(value) and 0 <= value <= 100


def optional_percent(value):
    return value if is_percent(value) else None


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
    if not is_percent(percent):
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


def object_or_empty(value):
    return value if isinstance(value, dict) else {}


def first(*values):
    return next((value for value in values if value is not None), None)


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


def build_claude_payload(result):
    """Claude Code's get_usage answer (the plan's rate_limits)."""
    if not isinstance(result, dict):
        raise SchemaError("Usage result is not an object")
    plan_type = result.get("subscription_type")
    limits = result.get("rate_limits")
    if result.get("rate_limits_available") is not True or not isinstance(
        limits, dict
    ):
        if is_unpaid_plan(plan_type):
            return no_subscription_payload(plan_type)
        if plan_type is None:
            return failure("unavailable", "auth_required")
        raise SchemaError("Rate limits are missing")

    def limit(kind):
        entries = limits.get("limits")
        return next(
            (
                entry for entry in entries
                if isinstance(entry, dict) and entry.get("kind") == kind
            ),
            {},
        ) if isinstance(entries, list) else {}

    weekly = limit("weekly_all")
    session = limit("session")
    scoped = limit("weekly_scoped")
    seven_day = object_or_empty(limits.get("seven_day"))
    five_hour = object_or_empty(limits.get("five_hour"))
    extra_usage = object_or_empty(limits.get("extra_usage"))
    model = object_or_empty(object_or_empty(scoped.get("scope")).get("model"))

    weekly_percent = first(seven_day.get("utilization"), weekly.get("percent"))
    if not is_percent(weekly_percent):
        if is_unpaid_plan(plan_type):
            return no_subscription_payload(plan_type)
        raise SchemaError("No weekly limit is available")
    monthly_limit = extra_usage.get("monthly_limit")
    return {
        "status": "ok",
        "available": True,
        "weekly_percent": weekly_percent,
        "weekly_reset_at": optional_string(
            first(seven_day.get("resets_at"), weekly.get("resets_at"))
        ),
        "session_percent": optional_percent(
            first(five_hour.get("utilization"), session.get("percent"))
        ),
        "session_reset_at": optional_string(
            first(five_hour.get("resets_at"), session.get("resets_at"))
        ),
        "scoped_name": optional_string(model.get("display_name")),
        "scoped_percent": optional_percent(scoped.get("percent")),
        "scoped_reset_at": optional_string(scoped.get("resets_at")),
        "monthly_percent": optional_percent(extra_usage.get("utilization")),
        "monthly_limit": (
            monthly_limit
            if is_finite_number(monthly_limit) and monthly_limit >= 0
            else None
        ),
        "plan_type": optional_string(plan_type),
    }


def grok_amount(value):
    if isinstance(value, dict):
        value = first(value.get("val"), value.get("value"))
    if is_finite_number(value) and value >= 0:
        return value
    return None


def build_grok_payload(result):
    """Grok's _x.ai/billing answer (credit use of the current period)."""
    if not isinstance(result, dict):
        raise SchemaError("Billing result is not an object")
    config = object_or_empty(result.get("config"))
    period = object_or_empty(config.get("currentPeriod"))
    reported = config.get("creditUsagePercent")
    monthly_limit = grok_amount(
        first(config.get("monthlyLimit"), result.get("monthlyLimit"))
    )
    used = grok_amount(first(config.get("used"), result.get("used")))
    period_type = optional_string(period.get("type"))
    kind = (period_type or "").upper()
    monthly = "MONTH" in kind
    end = optional_string(period.get("end"))

    if reported is not None:
        if not is_percent(reported):
            raise SchemaError("No usable credit figure")
        percent = reported
    elif monthly_limit and used is not None:
        # Monthly amounts do not reset at the end of a weekly window.
        percent = min(100, 100 * used / monthly_limit)
        if not monthly:
            end = None
        monthly = True
    elif end and (monthly or "WEEKLY" in kind):
        return {
            **failure("unavailable", "usage_unknown"),
            "period_name": "monthly" if monthly else "weekly",
            "weekly_reset_at": end,
        }
    else:
        return no_subscription_payload(result.get("subscription_tier"))

    return {
        "status": "ok",
        "available": True,
        "weekly_percent": percent,
        "usage_reported": reported is not None,
        "weekly_reset_at": end or optional_string(config.get("billingPeriodEnd")),
        "period_type": period_type,
        "period_name": "monthly" if monthly else "weekly",
        "monthly_limit": monthly_limit,
        "plan_type": optional_string(result.get("subscription_tier")),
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


def talk(argv, exchange, timeout_seconds=REQUEST_TIMEOUT_SECONDS):
    """Starts a CLI, runs exchange(process, reader, deadline), stops it."""
    process = None
    try:
        process = subprocess.Popen(
            argv,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            bufsize=0,
            cwd="/",
            start_new_session=True,
        )
        deadline = time.monotonic() + timeout_seconds
        reader = JsonLineReader(process.stdout.fileno())
        return exchange(process, reader, deadline)
    finally:
        stop_process(process)


def collect_usage(codex_bin=CODEX_BIN, timeout_seconds=REQUEST_TIMEOUT_SECONDS):
    def exchange(process, reader, deadline):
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
        return build_payload(reader.receive(2, deadline))

    return talk([codex_bin, "app-server", "--stdio"], exchange, timeout_seconds)


def collect_claude(claude_bin=CLAUDE_BIN, timeout_seconds=REQUEST_TIMEOUT_SECONDS):
    def exchange(process, reader, deadline):
        send(process, {
            "type": "control_request",
            "request_id": "usage",
            "request": {"subtype": "get_usage"},
        })
        return build_claude_payload(reader.receive_control("usage", deadline))

    return talk([claude_bin, *CLAUDE_ARGS], exchange, timeout_seconds)


def collect_grok(grok_bin=GROK_BIN, timeout_seconds=REQUEST_TIMEOUT_SECONDS):
    def exchange(process, reader, deadline):
        send(process, {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {"protocolVersion": 1, "clientCapabilities": {}},
        })
        reader.receive(1, deadline)
        send(process, {
            "jsonrpc": "2.0",
            "id": 2,
            "method": "_x.ai/billing",
            "params": {},
        })
        return build_grok_payload(reader.receive(2, deadline))

    return talk([grok_bin, "agent", "--no-leader", "stdio"], exchange, timeout_seconds)


def is_executable(path):
    return os.path.isfile(path) and os.access(path, os.X_OK)


def guarded(collect):
    try:
        return collect()
    except TimeoutError:
        return failure("error", "timeout")
    except ServerError as error:
        # Codex and Grok answer a missing login with "... authentication
        # required ...".
        message = error.error.get("message")
        if isinstance(message, str) and "authentication required" in message.lower():
            return failure("unavailable", "auth_required")
        return failure("error", "provider_error")
    except SchemaError:
        return failure("error", "invalid_response")
    except (ProtocolError, BrokenPipeError, ValueError):
        return failure("error", "protocol_error")
    except OSError:
        return failure("error", "helper_failed")
    except Exception:
        return failure("error", "internal_error")


def chatgpt_usage():
    auth_path = os.environ.get(
        "CODEX_AUTH", os.path.expanduser("~/.codex/auth.json")
    )
    if not is_executable(CODEX_BIN):
        expired = payload_if_subscription_expired(read_auth_document(auth_path))
        if expired is not None:
            return expired
        return failure("unavailable", "not_configured")

    payload = guarded(collect_usage)

    # Starting the App Server can refresh a stale ID token after a user renews.
    # Re-read it afterward so an old expiration date cannot mask a new plan.
    expired = payload_if_subscription_expired(read_auth_document(auth_path))
    if expired is not None:
        payload = expired
    return payload


def claude_usage():
    if not is_executable(CLAUDE_BIN):
        return failure("unavailable", "not_configured")
    return guarded(collect_claude)


def grok_usage():
    if not is_executable(GROK_BIN):
        return failure("unavailable", "not_configured")
    return guarded(collect_grok)


PROVIDERS = {
    "chatgpt": chatgpt_usage,
    "claude": claude_usage,
    "grok": grok_usage,
}


def emit(payload):
    print(json.dumps(payload, separators=(",", ":"), allow_nan=False))


def main(argv):
    provider = PROVIDERS.get(argv[1]) if len(argv) == 2 else None
    if provider is None:
        return 64
    emit(provider())
    return 0


def handle_termination(signum, _frame):
    raise SystemExit(128 + signum)


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, handle_termination)
    sys.exit(main(sys.argv))
