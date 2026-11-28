#!/usr/bin/env bash
# Fails if a tree about to be public contains local paths, this machine's
# user / host names, secrets, or files that never belong in a repo.
#   scripts/check-public.sh [dir]   (default: current directory)
set -euo pipefail
cd "${1:-.}"
fail=0
hit() {
  echo "check-public: $*"
  fail=1
}
skip=(-path ./.git -prune -o -path ./target -prune -o -path ./.publish -prune -o -path ./vendor-re -prune -o)

# find's exit status is checked: a directory it could not read was not scanned.
found=$(find . "${skip[@]}" -type f \( \
  -name '.env*' -o -name '*.pem' -o -name '*.key' -o -name '*.p12' -o -name '*.pfx' \
  -o -name 'id_rsa*' -o -name 'id_ed25519*' -o -name '*.log' -o -name '*.sqlite*' \
  -o -name '.netrc' -o -name 'credentials*' \) -print) || hit "find failed scanning for forbidden files"
while IFS= read -r f; do [ -z "$f" ] || hit "forbidden file: $f"; done <<<"$found"
found=$(find . "${skip[@]}" -type f -size +2M -print) || hit "find failed scanning for large files"
while IFS= read -r f; do [ -z "$f" ] || hit "file over 2 MiB: $f"; done <<<"$found"

patterns=(
  '/home/[A-Za-z0-9._-]+'
  '/Users/[A-Za-z0-9._-]+'
  '/root/'
  '[A-Za-z]:\\Users\\'
  '-----BEGIN [A-Z ]*PRIVATE KEY'
  'gh[pousr]_[A-Za-z0-9]{36}'
  'github_pat_[A-Za-z0-9_]{20,}'
  'AKIA[0-9A-Z]{16}'
  'AIza[0-9A-Za-z_-]{35}'
  'xox[abprs]-[A-Za-z0-9-]{10,}'
  'sk-[A-Za-z0-9_-]{32,}'
  '(api[_-]?key|secret|passw(or)?d|token)["'\'']?[[:space:]]*[:=][[:space:]]*["'\''][^"'\''[:space:]]{8,}'
)
# On a dev machine also look for who and where we are (CI runners are anonymous).
if [ -z "${CI:-}" ]; then
  user="${USER:-$(id -un)}"
  patterns+=("$HOME" "$user@" "@$(hostname)")
  host="$(hostname)"
  [ ${#host} -ge 3 ] && patterns+=("\\b${host}\\b")
  [ ${#user} -ge 5 ] && patterns+=("\\b${user}\\b")
  for email in "$(git config --global user.email || true)" "$(git config user.email || true)"; do
    [ -n "$email" ] && [[ "$email" != *noreply* ]] && patterns+=("$email")
  done
fi

# grep exits 1 for no match; 2 (unreadable file, bad pattern) means the
# tree was not fully scanned, even if it also found matches.
for p in "${patterns[@]}"; do
  rc=0
  out=$(grep -rnIE --exclude-dir=.git --exclude-dir=target --exclude-dir=.publish --exclude-dir=vendor-re \
    --exclude=check-public.sh -e "$p" .) || rc=$?
  if [ -n "$out" ]; then
    hit "matches /$p/:"
    echo "$out" | cut -c1-200 | head -20
  fi
  [ "$rc" -le 1 ] || hit "grep failed (exit $rc) scanning for /$p/"
done

[ "$fail" = 0 ] && echo "check-public: clean"
exit "$fail"
