/**
 * The CLI prints numbers it reads from the answers of the core binary.
 *
 * One real answer per method is recorded in core/tests/fixtures/answers/ and
 * a test of the core holds the binary to those files. Here a stand-in binary
 * (cli/test/fake-core.mjs) gives the CLI the same recorded answers, and the
 * tests check what the runner reads from them and what `muleforge analyze`
 * and `muleforge migrate` then print.
 */

import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { stripVTControlCharacters } from "node:util";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { analyzeCommand } from "../commands/analyze.js";
import { migrateCommand } from "../commands/migrate.js";
import { runCore } from "./runner.js";

function recordedAnswer(method: "analyze" | "migrate") {
  const file = new URL(
    `../../../core/tests/fixtures/answers/${method}.json`,
    import.meta.url,
  );
  return JSON.parse(readFileSync(file, "utf8")).answer;
}

/** A number of the recorded answer; a missing one must not compare equal to a missing one. */
function count(value: unknown): number {
  if (typeof value !== "number" || !Number.isInteger(value)) {
    throw new Error(`the recorded answer has no count here: ${String(value)}`);
  }
  return value;
}

const analyzed = recordedAnswer("analyze");
const migrated = recordedAnswer("migrate");

const analysisLine =
  `Analysis: ${count(analyzed.flow_count)} flow(s), ` +
  `${count(analyzed.total_elements)} element(s) inspected.`;
const migrationLine =
  `Migration complete: ${count(migrated.flow_count)} flow(s), ` +
  `${count(migrated.summary.total_elements)} element(s): ` +
  `${count(migrated.summary.done)} done, ` +
  `${count(migrated.summary.manual_review)} manual review, ` +
  `${count(migrated.summary.skipped)} skipped`;

const migrateOptions = {
  initGit: true,
  git: true,
  incrementalCommits: false,
  force: false,
  emitKongConfig: false,
  k8s: true,
  llmProvider: "claude",
  llm: true,
  config: "no-such-muleforge.config.yaml",
  interactive: false,
  dryRun: false,
  verbose: false,
};

/** Everything `run` writes for the user: console.log and the spinner on stderr. */
async function printedBy(run: () => Promise<void>): Promise<string> {
  const written: string[] = [];
  const log = vi.spyOn(console, "log").mockImplementation((...args) => {
    written.push(`${args.join(" ")}\n`);
  });
  const stderr = vi
    .spyOn(process.stderr, "write")
    .mockImplementation((chunk: string | Uint8Array) => {
      written.push(chunk.toString());
      return true;
    });
  try {
    await run();
  } finally {
    log.mockRestore();
    stderr.mockRestore();
  }
  return stripVTControlCharacters(written.join(""));
}

beforeEach(() => {
  vi.stubEnv(
    "MULEFORGE_CORE",
    fileURLToPath(new URL("../../test/fake-core.mjs", import.meta.url)),
  );
});

afterEach(() => {
  vi.unstubAllEnvs();
});

describe("the runner reads the answer of the core binary", () => {
  it("analyze: the flows and the elements", async () => {
    const result = await runCore({
      from: "app",
      to: undefined,
      config: {},
      flags: { dryRun: true },
    });

    expect(result).toMatchObject({
      flowCount: count(analyzed.flow_count),
      totalElements: count(analyzed.total_elements),
    });
  });

  it("migrate: the flows, and the elements and their outcomes from the summary", async () => {
    const result = await runCore({
      from: "app",
      to: "out",
      config: {},
      flags: {},
    });

    expect(result).toMatchObject({
      flowCount: count(migrated.flow_count),
      totalElements: count(migrated.summary.total_elements),
      done: count(migrated.summary.done),
      manualReview: count(migrated.summary.manual_review),
      skipped: count(migrated.summary.skipped),
    });
  });

  it("an answer without the numbers is an error, not a result of zeros", async () => {
    vi.stubEnv("MULEFORGE_FAKE_ANSWER", '{"flows":5}');

    await expect(
      runCore({ from: "app", to: undefined, config: {}, flags: { dryRun: true } }),
    ).rejects.toThrow(/analyze/);
  });
});

describe("the commands print the numbers of the answer", () => {
  it("muleforge analyze", async () => {
    const printed = await printedBy(() => analyzeCommand("app", {}));

    expect(printed).toContain(analysisLine);
  });

  it("muleforge migrate", async () => {
    const printed = await printedBy(() =>
      migrateCommand("app", "out", migrateOptions),
    );

    expect(printed).toContain(migrationLine);
  });

  it("muleforge migrate --dry-run prints the analysis, not a migration", async () => {
    const printed = await printedBy(() =>
      migrateCommand("app", "out", { ...migrateOptions, dryRun: true }),
    );

    expect(printed).toContain(analysisLine);
    expect(printed).not.toContain("Migration complete");
    expect(printed).not.toContain("MIGRATION_REPORT.md");
  });
});
