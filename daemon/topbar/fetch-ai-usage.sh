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

    jq -cn \
        --arg status "$status" \
        --arg reason "$reason" \
        --arg percent_key "$(percent_key "$provider")" \
        '{
            status: $status,
            reason: $reason,
            available: false,
            ($percent_key): null
        }'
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
    if ! jq -e --arg percent_key "$(percent_key "$provider")" '
        select(type == "object") |
        select(.status == "ok" or .status == "unavailable" or
            .status == "error") |
        select(.available | type == "boolean") |
        if .status == "ok" then
            select(.available == true) |
            select(.[$percent_key] | type == "number" and . == . and
                . >= 0 and . <= 100)
        else
            select(.available == false) |
            select(
                (.reason | type) == "string" and
                (.reason | length) > 0 and
                (.reason | length) <= 64
            )
        end
    ' <<<"$parsed" >/dev/null 2>&1; then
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

all_failed() {
    local reason="$1"
    local jq_args=()
    local jq_fields=()
    for provider in "${ONLY_PROVIDERS[@]}"; do
        jq_args+=(--argjson "$provider" "$(provider_failure "$provider" error "$reason")")
        jq_fields+=("$provider: \$$provider")
    done
    jq -cn "${jq_args[@]}" "{$(IFS=,; echo "${jq_fields[*]}")}"
}

if [[ ! -x "$TIMEOUT_BIN" ]]; then
    all_failed helper_missing
    exit
fi

tmp_dir="$(mktemp -d "${TMPDIR:-/tmp}/gnome-ai-usage.XXXXXX")" || {
    all_failed internal_error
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

jq_args=()
jq_fields=()
for provider in "${ONLY_PROVIDERS[@]}"; do
    jq_args+=(--argjson "$provider" "$(<"$tmp_dir/$provider.json")")
    jq_fields+=("$provider: \$$provider")
done

jq -cn "${jq_args[@]}" "{$(IFS=,; echo "${jq_fields[*]}")}"
