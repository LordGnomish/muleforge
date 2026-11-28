# Probes

A probe is a small Mule application with one element, or one variant of an
element, that is migrated, built, started and called. The tables in
[docs/mapping/MATRIX.md](../../../docs/mapping/MATRIX.md) say what the probes
showed, not what the mapping rules read like.

The 98 probes behind MATRIX.md (measured on 2026-11-25 and 2026-11-26) were
not kept. They are to be added here again over time, one directory per
probe, so that every row of the matrix can be measured again by anyone. Until
then only the probes listed below can be re-run; a row of the matrix without
a probe here stands as it was measured then.

| Probe | Element | Row in MATRIX.md |
|---|---|---|
| `http-listener-no-methods` | `http:listener` without `allowedMethods` | Sources, Converted |

## What is in a probe

| File | What it is |
|---|---|
| `app/src/main/mule/*.xml` | The Mule application |
| `requests.txt` | The requests that are sent to the started application, one per line: `METHOD /path [body]` |
| `expected.txt` | What a run gave when the probe was recorded |

`expected.txt` has, in this order: element, status and rule of every row of
`MIGRATION_REPORT.md`; the `from(...)` and `// TODO` lines of the route
classes; whether the emitted project built; whether the application started;
status and body of the answer to each request. A probe of an element that
breaks the build or the startup ends with `failed` there.

## Running one

```bash
core/tests/probes/run-probe.sh <probe> <work-dir> [<maven-local-repository>]
```

for example

```bash
core/tests/probes/run-probe.sh http-listener-no-methods /tmp/probes /tmp/probes-m2
```

The script

1. migrates `app/` with the core binary of this checkout (`cargo run`; or
   the binary `MULEFORGE_CORE_BIN` names) and the rules in `mappings/`,
2. builds the emitted project with `mvn -B -q -DskipTests package` (the
   generated tests are compiled and not run),
3. starts `target/quarkus-app/quarkus-run.jar` on port `PROBE_PORT` (18080)
   and waits up to `PROBE_START_TIMEOUT` (60) seconds for it,
4. sends the requests of `requests.txt` (with `Requests.java`, run by the
   JDK), and stops the application,
5. writes `<work-dir>/<probe>/result.txt` and compares it with
   `expected.txt`: exit status 0 if they are the same, 1 if not.

`<work-dir>/<probe>` is deleted at the start and holds the emitted project
and the logs (`migrate.log`, `build.log`, `app.log`) afterwards. Without a
third argument Maven uses its own local repository; the first build
downloads Quarkus and Camel into it. Nothing but bash, cargo, a JDK (21) and
Maven is needed; no Mule runtime is involved, so a probe shows what the
emitted application does and not that Mule does the same.

## Adding one

Write the application and `requests.txt`, run the script once (it ends with
status 1 and says that there is no `expected.txt`), read
`<work-dir>/<probe>/result.txt` and the emitted project, and if that is what
the element is meant to give, or a defect worth recording as it is, copy
`result.txt` to `expected.txt`. Then write the row in MATRIX.md from it.
