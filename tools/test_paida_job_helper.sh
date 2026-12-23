#!/usr/bin/env bash
set -euo pipefail

if [[ $EUID -ne 0 ]]; then
  echo "This test must run as root (CI invokes it with sudo)." >&2
  exit 1
fi

repo=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/bin" "$tmp/root/current" "$tmp/data" "$tmp/stops"
: >"$tmp/units"
: >"$tmp/stops-called"
: >"$tmp/job-args"

cat >"$tmp/root/current/paida" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$@" >>"$PAIDA_TEST_ARGS"
printf '%s\n' "--END-JOB--" >>"$PAIDA_TEST_ARGS"
STUB
chmod +x "$tmp/root/current/paida"

cat >"$tmp/bin/systemd-run" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
for arg in "$@"; do
  case "$arg" in --unit=*) printf '%s\n' "${arg#--unit=}" >>"$PAIDA_TEST_UNITS";; esac
done
while [[ $# -gt 0 && "$1" != "--" ]]; do shift; done
[[ "${1:-}" == "--" ]] || exit 3
shift
"$@"
STUB

cat >"$tmp/bin/systemctl" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
case "${1:-}" in
  list-units)
    pattern="${@: -1}"
    case "$pattern" in
      paida-job-7-*.service)
        echo "paida-job-7-legacytoken.service loaded active running transient"
        ;;
      paida-job-7.service)
        echo "paida-job-7.service loaded inactive dead /etc/systemd/system/paida-job-7.service"
        ;;
    esac
    ;;
  stop)
    printf '%s\n' "$2" >>"$PAIDA_TEST_STOPS"
    ;;
  *)
    exit 2
    ;;
esac
STUB

chmod +x "$tmp/bin/systemd-run" "$tmp/bin/systemctl"
export PATH="$tmp/bin:$PATH"
export PAIDA_ENV_FILE=/dev/null
export PAIDA_ROOT="$tmp/root"
export PAIDA_DATA_DIR="$tmp/data"
export PAIDA_USER=root
export PAIDA_JOB_STOP_DIR="$tmp/stops"
export PAIDA_MAINTENANCE_LOCK="$tmp/maintenance.lock"
export PAIDA_TEST_UNITS="$tmp/units"
export PAIDA_TEST_STOPS="$tmp/stops-called"
export PAIDA_TEST_ARGS="$tmp/job-args"

bash "$repo/deploy/paida-job" run 7 50 512 check
bash "$repo/deploy/paida-job" run 7 50 512 check

mapfile -t units <"$tmp/units"
[[ ${#units[@]} -eq 2 ]]
[[ "${units[0]}" != "${units[1]}" ]]
[[ $(grep -c '^--END-JOB--for unit in "${units[@]}"; do
  [[ "$unit" =~ ^paida-job-7-[0-9a-f]{32}$ ]]
done

bash "$repo/deploy/paida-job" stop 7
mapfile -t stopped <"$tmp/stops-called"
[[ ${#stopped[@]} -eq 2 ]]
grep -Fxq "paida-job-7-legacytoken.service" "$tmp/stops-called"
grep -Fxq "paida-job-7.service" "$tmp/stops-called"

# A stop arriving before the launcher starts must prevent systemd-run entirely.
if bash "$repo/deploy/paida-job" run 7 50 512 check; then
  echo "cancelled job unexpectedly launched" >&2
  exit 1
fi
[[ $(wc -l <"$tmp/units") -eq 2 ]]

echo "PAIDA_JOB_HELPER_TEST=PASS unique_units=PASS actual_child_invocation=PASS stop_all_attempts=PASS cancel_before_start=PASS"
 "$tmp/job-args") -eq 2 ]]
grep -Fxq "check" "$tmp/job-args"
grep -Fxq "$tmp/data" "$tmp/job-args"
for unit in "${units[@]}"; do
  [[ "$unit" =~ ^paida-job-7-[0-9a-f]{32}$ ]]
done

bash "$repo/deploy/paida-job" stop 7
mapfile -t stopped <"$tmp/stops-called"
[[ ${#stopped[@]} -eq 2 ]]
grep -Fxq "paida-job-7-legacytoken.service" "$tmp/stops-called"
grep -Fxq "paida-job-7.service" "$tmp/stops-called"

# A stop arriving before the launcher starts must prevent systemd-run entirely.
if bash "$repo/deploy/paida-job" run 7 50 512 check; then
  echo "cancelled job unexpectedly launched" >&2
  exit 1
fi
[[ $(wc -l <"$tmp/units") -eq 2 ]]

echo "PAIDA_JOB_HELPER_TEST=PASS unique_units=PASS stop_all_attempts=PASS cancel_before_start=PASS"
