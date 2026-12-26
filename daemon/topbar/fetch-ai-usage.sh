#!/usr/bin/env bash
# Plan usage of Claude, Grok and ChatGPT, read through their own CLIs
# (fetch-cli-usage.py). Prints one JSON object keyed by provider.
set -uo pipefail

umask 077

SCRIPT_PATH="$(readlink -f -- "${BASH_SOURCE[0]}")"
SCRIPT_DIR="$(dirname -- "$SCRIPT_PATH")"
CLI_HELPER="${CLI_HELPER:-$SCRIPT_DIR/fetch-cli-usage.py}"
PYTHON_BIN="${PYTHON_BIN:-/usr/bin/python3}"
TIMEOUT_BIN="${TIMEOUT_BIN:-/usr/bin/timeout}"

percent_key() {
    [[ "$1" == "chatgpt" ]] && echo display_percent || echo weekly_percent
}

provider_failure() {
    local provider="$1"
    local status="$2"
    local reason="$3"

    # All three fields are fixed internal strings, even when Python is missing.
    printf '{"status":"%s","reason":"%s","available":false,"%s":null}' \
        "$status" "$reason" "$(percent_key "$provider")"
}

fetch_provider() {
    local provider="$1"
    [[ -r "$CLI_HELPER" && -x "$PYTHON_BIN" && -x "$TIMEOUT_BIN" ]] || {
        provider_failure "$provider" unavailable helper_missing
        return
    }

    local parsed
    if ! parsed="$(
        "$TIMEOUT_BIN" --kill-after=2s 25s \
            "$PYTHON_BIN" "$CLI_HELPER" "$provider" 2>/dev/null
    )"; then
        provider_failure "$provider" error helper_failed
        return
    fi
    if ! "$PYTHON_BIN" -c '
import json, sys
p = json.load(sys.stdin)
json.dumps(p, allow_nan=False)
if p["status"] == "ok" and p["available"] is True:
    value = p[sys.argv[1]]
    if type(value) in (int, float) and 0 <= value <= 100:
        sys.exit(0)
elif p["status"] in ("unavailable", "error") and p["available"] is False:
    if isinstance(p["reason"], str) and 0 < len(p["reason"]) <= 64:
        sys.exit(0)
sys.exit(1)
' "$(percent_key "$provider")" <<<"$parsed" 2>/dev/null; then
        provider_failure "$provider" error invalid_response
        return
    fi

    printf '%s' "$parsed"
}

run_provider() {
    local provider="$1"
    local output="$2"
    if ! "$TIMEOUT_BIN" --kill-after=2s 32s \
        /usr/bin/bash "$SCRIPT_PATH" --provider "$provider" >"$output"; then
        provider_failure "$provider" error provider_timeout >"$output"
    fi
}

ALL_PROVIDERS=(claude grok chatgpt)

# Default: all providers. --only claude,grok limits the batch.
ONLY_PROVIDERS=()
case "${1:-}" in
    --provider)
        case "${2:-}" in
            claude|grok|chatgpt) fetch_provider "$2" ;;
            *) exit 64 ;;
        esac
        exit $?
        ;;
    --only)
        if [[ -z "${2:-}" ]]; then
            exit 64
        fi
        IFS=',' read -r -a ONLY_PROVIDERS <<< "${2}"
        for provider in "${ONLY_PROVIDERS[@]}"; do
            case "$provider" in
                claude|grok|chatgpt) ;;
                *) exit 64 ;;
            esac
        done
        ;;
    "")
        ;;
    *)
        exit 64
        ;;
esac

if [[ ${#ONLY_PROVIDERS[@]} -eq 0 ]]; then
    ONLY_PROVIDERS=("${ALL_PROVIDERS[@]}")
fi

emit_batch() {
    local reason="${1:-}" provider payload sep=''
    printf '{'
    for provider in "${ONLY_PROVIDERS[@]}"; do
        if [[ -n "$reason" ]]; then
            payload=$(provider_failure "$provider" error "$reason")
        else
            payload=$(<"$tmp_dir/$provider.json")
        fi
        printf '%s"%s":%s' "$sep" "$provider" "$payload"
        sep=,
    done
    printf '}\n'
}

if [[ ! -x "$TIMEOUT_BIN" ]]; then
    emit_batch helper_missing
    exit
fi

tmp_dir="$(mktemp -d "${TMPDIR:-/tmp}/gnome-ai-usage.XXXXXX")" || {
    emit_batch internal_error
    exit
}
trap 'rm -rf -- "$tmp_dir"' EXIT

declare -A provider_pids=()
for provider in "${ONLY_PROVIDERS[@]}"; do
    run_provider "$provider" "$tmp_dir/$provider.json" &
    provider_pids[$provider]=$!
done

for provider in "${!provider_pids[@]}"; do
    wait "${provider_pids[$provider]}" || true
done

emit_batch
