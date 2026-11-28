#!/usr/bin/env bash
# Run one probe: migrate its Mule application with the core binary of this
# checkout, build the emitted project, start the application, send the
# requests of the probe, stop the application, and compare what happened
# with the expected.txt of the probe. See README.md in this directory.
#
# Usage: run-probe.sh <probe> <work-dir> [<maven-local-repository>]
#    or: PROBE_WORK_DIR=<dir> [PROBE_MAVEN_REPO=<dir>] run-probe.sh <probe>
#
#   <probe>     name of a directory next to this script
#   <work-dir>  where the emitted project, the logs and result.txt go, in
#               <work-dir>/<probe>, which is deleted first
#   <maven-local-repository>
#               passed to Maven as maven.repo.local; Maven's own default if
#               it is not given
#
# Also read from the environment:
#   PROBE_PORT           HTTP port of the application (18080)
#   PROBE_START_TIMEOUT  seconds to wait for the application to start (60)
#   MULEFORGE_CORE_BIN   a core binary to use instead of `cargo run`
#
# Needs bash, cargo (unless MULEFORGE_CORE_BIN is set), a JDK and Maven. The
# requests are sent with the JDK (Requests.java).
#
# Exit status: 0 if result.txt is the expected.txt of the probe, 1 if it is
# not, 2 if the probe could not be run.
set -euo pipefail

probes_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$probes_dir/../../.." && pwd)"

probe="${1:-}"
work_root="${2:-${PROBE_WORK_DIR:-}}"
maven_repo="${3:-${PROBE_MAVEN_REPO:-}}"
port="${PROBE_PORT:-18080}"
start_timeout="${PROBE_START_TIMEOUT:-60}"

if [ -z "$probe" ] || [ -z "$work_root" ]; then
    echo "usage: run-probe.sh <probe> <work-dir> [<maven-local-repository>]" >&2
    exit 2
fi
if ! [[ "$probe" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]]; then
    echo "run-probe.sh: not a probe name: $probe" >&2
    exit 2
fi
probe_dir="$probes_dir/$probe"
if [ ! -d "$probe_dir/app" ]; then
    echo "run-probe.sh: no probe $probe (no directory $probe_dir/app)" >&2
    exit 2
fi

mkdir -p "$work_root"
work="$(cd "$work_root" && pwd)/$probe"
rm -rf -- "$work"
mkdir -p "$work/run"
emitted="$work/emitted"
result="$work/result.txt"

# The application this script starts is stopped however the script ends.
app_pid=""
stop_app() {
    if [ -n "$app_pid" ]; then
        kill "$app_pid" 2>/dev/null || true
        wait "$app_pid" 2>/dev/null || true
        app_pid=""
    fi
}
trap stop_app EXIT

# 1. Migrate.
request="$(printf '{"method":"migrate","params":{"input_path":"%s","output_path":"%s","mappings_dir":"%s"}}' \
    "$probe_dir/app" "$emitted" "$repo/mappings")"
if [ -n "${MULEFORGE_CORE_BIN:-}" ]; then
    core=("$MULEFORGE_CORE_BIN")
else
    core=(cargo run --quiet --manifest-path "$repo/core/Cargo.toml")
fi
if ! printf '%s\n' "$request" | "${core[@]}" > "$work/migrate.log" 2>&1; then
    echo "run-probe.sh: the migration failed, see $work/migrate.log" >&2
    exit 2
fi
if [ ! -f "$emitted/MIGRATION_REPORT.md" ]; then
    echo "run-probe.sh: nothing was emitted, see $work/migrate.log" >&2
    exit 2
fi

{
    echo "# report: element | status | rule"
    awk -F'|' '/^\| `/ {
        for (i = 2; i <= 7; i++) gsub(/^ +| +$/, "", $i)
        print $2 " | " $6 " | " $7
    }' "$emitted/MIGRATION_REPORT.md"
    echo "# routes: from(...) and TODO lines"
    grep -h -E '^[[:space:]]*(from\(|// TODO)' \
        "$emitted"/src/main/java/generated/routes/*.java | sed -E 's/^[[:space:]]+//' || true
} > "$result"

# 2. Build. The generated tests are compiled and not run.
mvn_args=(-B -q -DskipTests)
if [ -n "$maven_repo" ]; then
    mvn_args+=("-Dmaven.repo.local=$maven_repo")
fi
echo "# build" >> "$result"
if (cd "$emitted" && mvn "${mvn_args[@]}" package) > "$work/build.log" 2>&1; then
    echo "ok" >> "$result"

    # 3. Start, in a directory of its own under the work directory.
    echo "# start" >> "$result"
    (cd "$work/run" && exec java "-Dquarkus.http.port=$port" \
        -jar "$emitted/target/quarkus-app/quarkus-run.jar") > "$work/app.log" 2>&1 &
    app_pid=$!
    started=no
    for _ in $(seq "$start_timeout"); do
        if grep -q "Listening on:" "$work/app.log"; then
            started=yes
            break
        fi
        if ! kill -0 "$app_pid" 2>/dev/null; then
            break
        fi
        sleep 1
    done

    if [ "$started" = yes ]; then
        echo "ok" >> "$result"
        # 4. The requests of the probe.
        if [ -f "$probe_dir/requests.txt" ]; then
            echo "# requests" >> "$result"
            java "$probes_dir/Requests.java" "http://localhost:$port" \
                "$probe_dir/requests.txt" >> "$result" 2> "$work/requests.log" ||
                echo "the requests could not be sent, see requests.log" >> "$result"
        fi
    else
        echo "failed" >> "$result"
    fi
    stop_app
else
    echo "failed" >> "$result"
fi

# 5. Compare.
cat "$result"
if [ ! -f "$probe_dir/expected.txt" ]; then
    echo "probe $probe: no expected.txt to compare with; the result is $result" >&2
    exit 1
fi
if diff -u "$probe_dir/expected.txt" "$result" > "$work/result.diff"; then
    echo "probe $probe: as expected"
else
    cat "$work/result.diff" >&2
    echo "probe $probe: not as expected (logs in $work)" >&2
    exit 1
fi
