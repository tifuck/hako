#!/usr/bin/env bash
set -uo pipefail

umask 077

SCRIPT_PATH="$(readlink -f -- "${BASH_SOURCE[0]}")"
SCRIPT_DIR="$(dirname -- "$SCRIPT_PATH")"
CLAUDE_CREDENTIALS="${CLAUDE_CREDENTIALS:-$HOME/.claude/.credentials.json}"
GROK_CREDENTIALS="${GROK_CREDENTIALS:-$HOME/.grok/auth.json}"
OPENROUTER_CREDENTIALS="${OPENROUTER_CREDENTIALS:-$HOME/.config/openrouter/api-key}"
CLAUDE_BIN="${CLAUDE_BIN:-$HOME/.local/bin/claude}"
GROK_BIN="${GROK_BIN:-$HOME/.grok/bin/grok}"
CODEX_HELPER="${CODEX_HELPER:-$SCRIPT_DIR/fetch-codex-usage.py}"
CURL_BIN="${CURL_BIN:-/usr/bin/curl}"
PYTHON_BIN="${PYTHON_BIN:-/usr/bin/python3}"
TIMEOUT_BIN="${TIMEOUT_BIN:-/usr/bin/timeout}"
CLAUDE_USAGE_URL="https://api.anthropic.com/api/oauth/usage"
GROK_USAGE_URL="https://cli-chat-proxy.grok.com/v1/billing?format=credits"
GROK_BILLING_URL="https://cli-chat-proxy.grok.com/v1/billing"
OPENROUTER_CREDITS_URL="https://openrouter.ai/api/v1/credits"
GROK_CLIENT_VERSION="${GROK_CLIENT_VERSION:-0.2.118}"

HTTP_BODY=""
HTTP_STATUS=""

provider_failure() {
    local provider="$1"
    local status="$2"
    local reason="$3"
    local percent_key="weekly_percent"
    [[ "$provider" == "chatgpt" ]] && percent_key="display_percent"

    jq -cn \
        --arg status "$status" \
        --arg reason "$reason" \
        --arg percent_key "$percent_key" \
        '{
            status: $status,
            reason: $reason,
            available: false,
            ($percent_key): null
        }'
}

request_usage() {
    local url="$1"
    local token="$2"
    shift 2

    HTTP_BODY=""
    HTTP_STATUS="000"
    [[ "$url" == "$CLAUDE_USAGE_URL" || "$url" == "$GROK_USAGE_URL" ||
        "$url" == "$GROK_BILLING_URL" || "$url" == "$OPENROUTER_CREDITS_URL" ]] ||
        return
    [[ -x "$CURL_BIN" && -n "$token" && "$token" != *$'\n'* &&
        "$token" != *$'\r'* ]] || return

    local response
    if ! response="$(
        printf 'Authorization: Bearer %s\n' "$token" |
            "$CURL_BIN" \
                --disable \
                --silent \
                --show-error \
                --proto '=https' \
                --connect-timeout 4 \
                --max-time 10 \
                --max-filesize 1048576 \
                --retry 2 \
                --retry-all-errors \
                --retry-delay 1 \
                --retry-max-time 18 \
                --compressed \
                --header @- \
                --header 'Accept: application/json' \
                --write-out $'\n%{http_code}' \
                "$@" \
                "$url" 2>/dev/null
    )"; then
        return
    fi

    HTTP_STATUS="${response##*$'\n'}"
    HTTP_BODY="${response%$'\n'*}"
    [[ "$HTTP_STATUS" =~ ^[0-9]{3}$ ]] || {
        HTTP_BODY=""
        HTTP_STATUS="000"
    }
}

body_signals_no_subscription() {
    # ChatGPT's lapse arrived as 401 token_expired, not 403. Treat the same
    # explicit unpaid/expiry phrases as no plan for Claude and Grok too.
    local lowered
    lowered="$(printf '%s' "$HTTP_BODY" | tr '[:upper:]' '[:lower:]')"
    [[ -n "$lowered" ]] || return 1
    case "$lowered" in
        *token_expired*|\
        *'authentication token is expired'*|\
        *subscription_expired*|\
        *'subscription expired'*|\
        *no_subscription*|\
        *'no active subscription'*|\
        *'not subscribed'*|\
        *payment_required*|\
        *'payment required'*|\
        *'plan expired'*|\
        *plan_expired*)
            return 0
            ;;
    esac
    return 1
}

claude_credentials_have_no_subscription() {
    [[ -r "$CLAUDE_CREDENTIALS" ]] || return 1
    jq -e '
        (.claudeAiOauth // {}) as $oauth |
        (($oauth.subscriptionType // "") | ascii_downcase) as $type |
        (($oauth.rateLimitTier // "") | ascii_downcase) as $tier |
        (
            ($type | test("^(free|none|unpaid|expired|inactive)([_-]|$)"))
            or ($tier == "default_claude_zero")
            or ($tier | startswith("free"))
        )
    ' "$CLAUDE_CREDENTIALS" >/dev/null 2>&1
}

http_failure() {
    local provider="$1"
    case "$HTTP_STATUS" in
        000|408)
            provider_failure "$provider" error network_error
            ;;
        401)
            if body_signals_no_subscription; then
                case "$provider" in
                    claude|grok|chatgpt)
                        provider_failure "$provider" unavailable no_subscription
                        ;;
                    *)
                        provider_failure "$provider" unavailable auth_required
                        ;;
                esac
            else
                provider_failure "$provider" unavailable auth_required
            fi
            ;;
        402)
            # Payment required is a billed-plan lapse, not a transient outage.
            case "$provider" in
                claude|grok|chatgpt)
                    provider_failure "$provider" unavailable no_subscription
                    ;;
                *)
                    provider_failure "$provider" error http_error
                    ;;
            esac
            ;;
        403)
            # For subscription-backed plan meters, 403 is a clear "no access to
            # this plan" signal — hide those cards rather than keep UNAVAILABLE.
            case "$provider" in
                claude|grok|chatgpt)
                    provider_failure "$provider" unavailable no_subscription
                    ;;
                *)
                    provider_failure "$provider" unavailable access_denied
                    ;;
            esac
            ;;
        425|429)
            provider_failure "$provider" error rate_limited
            ;;
        5??)
            provider_failure "$provider" error server_error
            ;;
        *)
            provider_failure "$provider" error http_error
            ;;
    esac
}

# True when a 200 Grok billing body has no active allotment we can meter.
# Ambiguous / partial documents return false so we keep treating them as errors.
grok_body_has_no_subscription() {
    jq -e '
        def object_or_empty:
            if type == "object" then . else {} end;
        def valid_percent:
            type == "number" and . == . and . >= 0 and . <= 100;
        def valid_nonnegative:
            type == "number" and . == . and . >= 0;
        def valid_positive:
            valid_nonnegative and . > 0;
        def amount:
            if valid_nonnegative then .
            elif type == "object" then
                (.val // .value) |
                if valid_nonnegative then . else null end
            else null end;
        def optional_string:
            if type == "string" and length > 0 and length <= 512
            then . else null end;

        select(type == "object") |
        (.config | object_or_empty) as $config |
        ($config.currentPeriod | object_or_empty) as $period |
        ($config.creditUsagePercent) as $reported_percent |
        (($config.monthlyLimit // .monthlyLimit) | amount) as $monthly_limit |
        (($config.used // .used) | amount) as $used |
        ($period.end | optional_string) as $period_end |
        (
            ($reported_percent | valid_percent) or
            (
                ($period.type | type) == "string" and
                ($period.type | test("WEEKLY"; "i")) and
                ($period_end != null)
            ) or
            (
                ($monthly_limit | valid_positive) and
                ($used | valid_nonnegative)
            )
        ) as $has_allotment |
        select($has_allotment | not)
    ' >/dev/null 2>&1
}

parse_claude_payload() {
    jq -ce '
        def object_or_empty:
            if type == "object" then . else {} end;
        def array_or_empty:
            if type == "array" then . else [] end;
        def valid_percent:
            type == "number" and . == . and . >= 0 and . <= 100;
        def optional_percent:
            if valid_percent then . else null end;
        def optional_string:
            if type == "string" and length > 0 and length <= 512
            then . else null end;
        def optional_nonnegative_number:
            if type == "number" and . == . and . >= 0 then . else null end;

        select(type == "object") |
        (.limits | array_or_empty) as $limits |
        (($limits | map(select(
            type == "object" and .kind == "weekly_all")) | first) // {}) as $weekly |
        (($limits | map(select(
            type == "object" and .kind == "session")) | first) // {}) as $session |
        (($limits | map(select(
            type == "object" and .kind == "weekly_scoped")) | first) // {}) as $scoped |
        (.seven_day | object_or_empty) as $seven_day |
        (.five_hour | object_or_empty) as $five_hour |
        (.extra_usage | object_or_empty) as $extra_usage |
        ($scoped.scope | object_or_empty) as $scope |
        ($scope.model | object_or_empty) as $model |
        ($seven_day.utilization // $weekly.percent) as $weekly_percent |
        select($weekly_percent | valid_percent) |
        {
            status: "ok",
            available: true,
            weekly_percent: $weekly_percent,
            weekly_reset_at: (
                ($seven_day.resets_at // $weekly.resets_at) | optional_string),
            session_percent: (
                ($five_hour.utilization // $session.percent) | optional_percent),
            session_reset_at: (
                ($five_hour.resets_at // $session.resets_at) | optional_string),
            scoped_name: ($model.display_name | optional_string),
            scoped_percent: ($scoped.percent | optional_percent),
            scoped_reset_at: ($scoped.resets_at | optional_string),
            monthly_percent: ($extra_usage.utilization | optional_percent),
            monthly_limit: (
                $extra_usage.monthly_limit | optional_nonnegative_number)
        }
    '
}

parse_grok_payload() {
    jq -ce '
        def object_or_empty:
            if type == "object" then . else {} end;
        def valid_percent:
            type == "number" and . == . and . >= 0 and . <= 100;
        def valid_nonnegative:
            type == "number" and . == . and . >= 0;
        def valid_positive:
            valid_nonnegative and . > 0;
        def optional_string:
            if type == "string" and length > 0 and length <= 512
            then . else null end;
        def amount:
            if valid_nonnegative then .
            elif type == "object" then
                (.val // .value) |
                if valid_nonnegative then . else null end
            else null end;

        select(type == "object") |
        . as $root |
        ($root.config | object_or_empty) as $config |
        ($config.currentPeriod | object_or_empty) as $period |
        ($config.creditUsagePercent) as $reported_percent |
        (($config.monthlyLimit // $root.monthlyLimit) | amount) as $monthly_limit |
        (($config.used // $root.used) | amount) as $used |
        (
            if ($reported_percent | valid_percent) then $reported_percent
            elif $reported_percent != null then null
            elif (($period.type | type) == "string" and
                ($period.type | test("WEEKLY"; "i")) and
                (($period.end | optional_string) != null)) then 0
            elif (($monthly_limit | valid_positive) and
                ($used | valid_nonnegative)) then
                ([100, (100 * $used / $monthly_limit)] | min)
            else null end
        ) as $percent |
        select($percent | valid_percent) |
        (
            if (($period.type | type) == "string" and
                ($period.type | test("MONTH"; "i"))) or
                (($reported_percent == null) and ($monthly_limit | valid_positive) and
                ($used | valid_nonnegative))
            then "monthly" else "weekly" end
        ) as $period_name |
        {
            status: "ok",
            available: true,
            weekly_percent: $percent,
            usage_reported: ($reported_percent | valid_percent),
            weekly_reset_at: (
                ($period.end // $config.billingPeriodEnd) | optional_string),
            period_type: ($period.type | optional_string),
            period_name: $period_name,
            monthly_limit: $monthly_limit
        }
    '
}

read_claude_token() {
    jq -er '
        .claudeAiOauth.accessToken |
        select(type == "string" and length > 0)
    ' "$CLAUDE_CREDENTIALS" 2>/dev/null
}

refresh_claude_token() {
    [[ -x "$CLAUDE_BIN" && -x "$TIMEOUT_BIN" ]] || return 1
    "$TIMEOUT_BIN" --kill-after=2s 12s "$CLAUDE_BIN" \
        -p "/usage" \
        --max-budget-usd 0.000001 \
        --output-format text >/dev/null 2>&1
}

request_claude() {
    request_usage \
        "$CLAUDE_USAGE_URL" \
        "$1" \
        --header 'anthropic-beta: oauth-2025-04-20' \
        --header 'anthropic-version: 2023-06-01' \
        --header 'User-Agent: claude-code/status-bar'
}

fetch_claude() {
    [[ -r "$CLAUDE_CREDENTIALS" ]] || {
        provider_failure claude unavailable not_configured
        return
    }

    if claude_credentials_have_no_subscription; then
        provider_failure claude unavailable no_subscription
        return
    fi

    local token
    if ! token=$(read_claude_token) || [[ -z "$token" ]]; then
        provider_failure claude unavailable credentials_invalid
        return
    fi

    request_claude "$token"
    if [[ "$HTTP_STATUS" == "401" ]]; then
        refresh_claude_token || true
        if claude_credentials_have_no_subscription; then
            provider_failure claude unavailable no_subscription
            return
        fi
        if ! token=$(read_claude_token) || [[ -z "$token" ]]; then
            provider_failure claude unavailable auth_required
            return
        fi
        request_claude "$token"
    fi

    if [[ "$HTTP_STATUS" != "200" ]]; then
        http_failure claude
        return
    fi

    local parsed
    if ! parsed="$(parse_claude_payload <<<"$HTTP_BODY" 2>/dev/null)"; then
        provider_failure claude error invalid_response
        return
    fi
    printf '%s' "$parsed"
}

read_grok_token() {
    jq -er '
        [
            to_entries[] |
            select(.value | type == "object") |
            select(.value.key | type == "string" and length > 0) |
            {name: .key, token: .value.key}
        ] |
        sort_by(if (.name | contains("auth.x.ai")) then 0 else 1 end) |
        .[0].token // empty
    ' "$GROK_CREDENTIALS" 2>/dev/null
}

refresh_grok_token() {
    [[ -x "$GROK_BIN" && -x "$TIMEOUT_BIN" ]] || return 1
    "$TIMEOUT_BIN" --kill-after=2s 12s "$GROK_BIN" models >/dev/null 2>&1
}

request_grok() {
    local url="$1"
    local token="$2"
    request_usage \
        "$url" \
        "$token" \
        --header 'x-grok-client-mode: grok-build' \
        --header "x-grok-client-version: $GROK_CLIENT_VERSION" \
        --header 'x-grok-client-identifier: grok-build'
}

fetch_grok() {
    [[ -r "$GROK_CREDENTIALS" ]] || {
        provider_failure grok unavailable not_configured
        return
    }

    local token
    if ! token=$(read_grok_token) || [[ -z "$token" ]]; then
        provider_failure grok unavailable credentials_invalid
        return
    fi

    request_grok "$GROK_USAGE_URL" "$token"
    if [[ "$HTTP_STATUS" == "401" ]]; then
        refresh_grok_token || true
        if ! token=$(read_grok_token) || [[ -z "$token" ]]; then
            provider_failure grok unavailable auth_required
            return
        fi
        request_grok "$GROK_USAGE_URL" "$token"
    fi

    if [[ "$HTTP_STATUS" != "200" ]]; then
        http_failure grok
        return
    fi

    local parsed
    if parsed="$(parse_grok_payload <<<"$HTTP_BODY" 2>/dev/null)"; then
        printf '%s' "$parsed"
        return
    fi

    local credits_body="$HTTP_BODY"
    request_grok "$GROK_BILLING_URL" "$token"
    if [[ "$HTTP_STATUS" != "200" ]]; then
        # First endpoint returned 200 but unparseable; if it clearly has no
        # allotment, treat as no subscription instead of a transient HTTP error
        # from the fallback call.
        if grok_body_has_no_subscription <<<"$credits_body"; then
            provider_failure grok unavailable no_subscription
            return
        fi
        http_failure grok
        return
    fi
    if parsed="$(parse_grok_payload <<<"$HTTP_BODY" 2>/dev/null)"; then
        printf '%s' "$parsed"
        return
    fi
    if grok_body_has_no_subscription <<<"$HTTP_BODY" ||
        grok_body_has_no_subscription <<<"$credits_body"; then
        provider_failure grok unavailable no_subscription
        return
    fi
    provider_failure grok error invalid_response
}

fetch_chatgpt() {
    [[ -r "$CODEX_HELPER" && -x "$PYTHON_BIN" && -x "$TIMEOUT_BIN" ]] || {
        provider_failure chatgpt unavailable helper_missing
        return
    }

    local parsed
    if ! parsed="$(
        "$TIMEOUT_BIN" --kill-after=2s 18s \
            "$PYTHON_BIN" "$CODEX_HELPER" 2>/dev/null
    )"; then
        provider_failure chatgpt error helper_failed
        return
    fi
    if ! jq -e '
        select(type == "object") |
        select(.status == "ok" or .status == "unavailable" or
            .status == "error") |
        select(.available | type == "boolean") |
        if .status == "ok" then
            select(.available == true) |
            select(.display_percent | type == "number" and . == . and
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
        provider_failure chatgpt error invalid_response
        return
    fi

    printf '%s' "$parsed"
}

parse_openrouter_payload() {
    jq -ce '
        def object_or_empty:
            if type == "object" then . else {} end;
        def valid_nonnegative:
            type == "number" and . == . and . >= 0;
        def optional_nonnegative:
            if valid_nonnegative then . else null end;

        select(type == "object") |
        (.data | object_or_empty) as $data |
        ($data.total_credits | optional_nonnegative) as $total |
        ($data.total_usage | optional_nonnegative) as $usage |
        select($total != null and $usage != null) |
        (
            if $total > 0 then ([100, (100 * $usage / $total)] | min)
            elif $usage > 0 then 100
            else 0 end
        ) as $percent |
        {
            status: "ok",
            available: true,
            weekly_percent: $percent,
            remaining_usd: ([0, ($total - $usage)] | max),
            total_credits: $total,
            total_usage: $usage,
            period_name: "credits"
        }
    '
}

read_openrouter_token() {
    if [[ -n "${OPENROUTER_API_KEY:-}" &&
        "${OPENROUTER_API_KEY}" != *$'\n'* &&
        "${OPENROUTER_API_KEY}" != *$'\r'* ]]; then
        printf '%s' "$OPENROUTER_API_KEY"
        return 0
    fi

    [[ -r "$OPENROUTER_CREDENTIALS" ]] || return 1

    # Plain-text key file (preferred) or small JSON objects with apiKey/key.
    local raw
    raw="$(tr -d '\r' <"$OPENROUTER_CREDENTIALS" 2>/dev/null)" || return 1
    # Drop a single trailing newline from text editors / printf.
    raw="${raw%$'\n'}"
    [[ -n "$raw" && "$raw" != *$'\n'* ]] || return 1

    if [[ "$raw" == \{* ]]; then
        jq -er '
            (.apiKey // .api_key // .key // empty) |
            select(type == "string" and length > 0)
        ' <<<"$raw" 2>/dev/null
        return
    fi

    printf '%s' "$raw"
}

fetch_openrouter() {
    local token
    if ! token=$(read_openrouter_token) || [[ -z "$token" ]]; then
        provider_failure openrouter unavailable not_configured
        return
    fi

    request_usage "$OPENROUTER_CREDITS_URL" "$token"
    if [[ "$HTTP_STATUS" != "200" ]]; then
        http_failure openrouter
        return
    fi

    local parsed
    if ! parsed="$(parse_openrouter_payload <<<"$HTTP_BODY" 2>/dev/null)"; then
        provider_failure openrouter error invalid_response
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
        return
    fi

    if ! jq -e '
        type == "object" and
        (.status == "ok" or .status == "unavailable" or .status == "error") and
        (.available | type == "boolean") and
        (if .status == "ok" then .available == true else .available == false end)
    ' "$output" >/dev/null 2>&1; then
        provider_failure "$provider" error invalid_output >"$output"
    fi
}

# Default: all providers. --only claude,openrouter limits the batch.
ONLY_PROVIDERS=()
case "${1:-}" in
    --parse-claude)
        parse_claude_payload
        exit $?
        ;;
    --parse-grok)
        parse_grok_payload
        exit $?
        ;;
    --parse-openrouter)
        parse_openrouter_payload
        exit $?
        ;;
    --provider)
        case "${2:-}" in
            claude) fetch_claude ;;
            grok) fetch_grok ;;
            chatgpt) fetch_chatgpt ;;
            openrouter) fetch_openrouter ;;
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
                claude|grok|chatgpt|openrouter) ;;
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
    ONLY_PROVIDERS=(claude grok chatgpt openrouter)
fi

if [[ ! -x "$TIMEOUT_BIN" ]]; then
    jq -cn \
        --argjson claude "$(provider_failure claude error helper_missing)" \
        --argjson grok "$(provider_failure grok error helper_missing)" \
        --argjson chatgpt "$(provider_failure chatgpt error helper_missing)" \
        --argjson openrouter "$(provider_failure openrouter error helper_missing)" \
        '{claude: $claude, grok: $grok, chatgpt: $chatgpt, openrouter: $openrouter}'
    exit
fi

tmp_dir="$(mktemp -d "${TMPDIR:-/tmp}/gnome-ai-usage.XXXXXX")" || {
    jq -cn \
        --argjson claude "$(provider_failure claude error internal_error)" \
        --argjson grok "$(provider_failure grok error internal_error)" \
        --argjson chatgpt "$(provider_failure chatgpt error internal_error)" \
        --argjson openrouter "$(provider_failure openrouter error internal_error)" \
        '{claude: $claude, grok: $grok, chatgpt: $chatgpt, openrouter: $openrouter}'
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
