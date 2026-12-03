/**
 * Spawns the Rust core binary and invokes migration via JSON-RPC over stdio.
 *
 * Protocol: one request on stdin, one answer as the last line on stdout.
 *   → { method: "analyze", params: { ... } }
 *   ← { flow_count: 5, total_elements: 13, config_count: 1, property_count: 3 }
 *   → { method: "migrate", params: { ... } }
 *   ← { flow_count: 5, summary: { done: 15, manual_review: 4, skipped: 0, total_elements: 19 } }
 *
 * A real answer per method is recorded in core/tests/fixtures/answers/. A
 * test of the core holds the binary to those files and answers.test.ts holds
 * this module to them, so the two sides cannot drift apart unnoticed.
 */

import { spawn, type ChildProcess } from "node:child_process";
import { existsSync } from "node:fs";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";
import type { MuleForgeConfig } from "../config.js";

export interface RunInput {
  from: string;
  to: string | undefined;
  config: MuleForgeConfig;
  flags: Record<string, unknown>;
}

/** The answer to `analyze`: the application was read and nothing was written. */
export interface AnalyzeResult {
  kind: "analyze";
  flowCount: number;
  /** `total_elements`: the top-level elements of the flows, nested ones not counted. */
  totalElements: number;
}

/** The answer to `migrate`. */
export interface MigrateResult {
  kind: "migrate";
  flowCount: number;
  /**
   * `summary.total_elements`: the elements of the migration report, which is
   * done + manualReview + skipped. The binary uses the name `total_elements`
   * for this and for the different number `analyze` gives.
   */
  totalElements: number;
  done: number;
  manualReview: number;
  skipped: number;
}

export type RunResult = AnalyzeResult | MigrateResult;

type Method = RunResult["kind"];

function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isCount(value: unknown): value is number {
  return typeof value === "number" && Number.isInteger(value) && value >= 0;
}

/** Read one line of the binary's stdout as its answer to `method`, if it is one. */
function asAnswer(method: Method, line: string): RunResult | undefined {
  let answer: unknown;
  try {
    answer = JSON.parse(line);
  } catch {
    return undefined; // not JSON: output of git, or a log line
  }
  if (!isObject(answer) || !isCount(answer.flow_count)) return undefined;
  const flowCount = answer.flow_count;

  if (method === "analyze") {
    if (!isCount(answer.total_elements)) return undefined;
    return { kind: "analyze", flowCount, totalElements: answer.total_elements };
  }

  const summary = answer.summary;
  if (
    !isObject(summary) ||
    !isCount(summary.total_elements) ||
    !isCount(summary.done) ||
    !isCount(summary.manual_review) ||
    !isCount(summary.skipped)
  ) {
    return undefined;
  }
  return {
    kind: "migrate",
    flowCount,
    totalElements: summary.total_elements,
    done: summary.done,
    manualReview: summary.manual_review,
    skipped: summary.skipped,
  };
}

/**
 * The answer of the binary to `method`: the last line of its stdout that
 * carries the numbers of that method. Without one there is nothing to report,
 * and that is an error, not a result of zeros.
 */
export function readAnswer(method: Method, stdout: string): RunResult {
  const lines = stdout.trim().split("\n").filter(Boolean);
  for (let i = lines.length - 1; i >= 0; i--) {
    const answer = asAnswer(method, lines[i]);
    if (answer) return answer;
  }
  throw new Error(
    `muleforge-core did not answer \`${method}\` with the numbers the CLI reads.\n` +
      `Its last line was: ${lines.at(-1) ?? "(nothing)"}`,
  );
}

/**
 * Find the muleforge-core binary. Search order:
 * 1. $MULEFORGE_CORE environment variable
 * 2. Bundled binary next to CLI (../core/target/release/muleforge-core)
 * 3. cargo build output (../core/target/debug/muleforge-core)
 * 4. System PATH
 */
function findCoreBinary(): string {
  const envPath = process.env.MULEFORGE_CORE;
  if (envPath && existsSync(envPath)) return envPath;

  const __dirname = dirname(fileURLToPath(import.meta.url));
  const candidates = [
    join(__dirname, "..", "..", "..", "core", "target", "release", "muleforge-core"),
    join(__dirname, "..", "..", "..", "core", "target", "debug", "muleforge-core"),
  ];

  for (const candidate of candidates) {
    if (existsSync(candidate)) return candidate;
  }

  // Fall back to PATH
  return "muleforge-core";
}

export function runCore(
  input: RunInput & { flags: { dryRun: true } },
): Promise<AnalyzeResult>;
export function runCore(input: RunInput): Promise<RunResult>;
export async function runCore(input: RunInput): Promise<RunResult> {
  // For MVP-0, we call the Rust library directly via a simple stdin/stdout protocol.
  // The Rust binary reads a JSON config from stdin, runs the migration, and writes
  // the result as JSON to stdout.
  //
  // Since the Rust binary is a thin wrapper, we use cargo run as fallback.

  const coreBin = findCoreBinary();
  const method: Method = input.flags.dryRun ? "analyze" : "migrate";

  const request = {
    method,
    params: {
      input_path: input.from,
      output_path: input.to,
      mappings_dir: join(dirname(fileURLToPath(import.meta.url)), "..", "..", "..", "mappings"),
      force: input.flags.force ?? false,
      emit_k8s: input.flags.k8s ?? true,
      emit_kong_config: input.flags.emitKongConfig ?? false,
      no_llm: !(input.flags.llm ?? true),
      incremental_commits: input.flags.incrementalCommits ?? false,
      llm: input.config.llm ?? null,
      docgen: input.config.docgen ?? { enabled: true },
    },
  };

  return new Promise<RunResult>((resolve, reject) => {
    let proc: ChildProcess;

    try {
      proc = spawn(coreBin, [], {
        stdio: ["pipe", "pipe", "pipe"],
        env: { ...process.env },
      });
    } catch (err) {
      // If binary not found, provide helpful message
      reject(
        new Error(
          `Could not find muleforge-core binary.\n` +
            `Build it first: cd core && cargo build --release\n` +
            `Or set MULEFORGE_CORE=/path/to/binary`
        )
      );
      return;
    }

    let stdout = "";
    let stderr = "";

    proc.stdout?.on("data", (data: Buffer) => {
      const text = data.toString();
      stdout += text;

      // Parse line-by-line for streaming events
      for (const line of text.split("\n")) {
        if (!line.trim()) continue;
        try {
          const event = JSON.parse(line);
          if (event.event === "progress") {
            process.stderr.write(
              `\r  ${event.stage}: ${event.done}/${event.total}`
            );
          }
        } catch {
          // Not JSON — might be log output
        }
      }
    });

    proc.stderr?.on("data", (data: Buffer) => {
      stderr += data.toString();
    });

    proc.on("close", (code: number | null) => {
      if (code !== 0) {
        reject(
          new Error(
            `muleforge-core exited with code ${code}\n${stderr}`
          )
        );
        return;
      }

      try {
        resolve(readAnswer(method, stdout));
      } catch (err) {
        reject(err);
      }
    });

    proc.on("error", (err: Error) => {
      reject(
        new Error(
          `Failed to spawn muleforge-core: ${err.message}\n` +
            `Build it first: cd core && cargo build --release`
        )
      );
    });

    // Send the request
    proc.stdin?.write(JSON.stringify(request) + "\n");
    proc.stdin?.end();
  });
}
