/**
 * `muleforge analyze` command. Read-only: reports what a migration would do.
 */

import chalk from "chalk";
import { loadConfig } from "../config.js";
import { runCore, type AnalyzeResult } from "../core/runner.js";

interface AnalyzeOptions {
  config?: string;
  output?: string;
}

/** The line that reports an analysis, for `analyze` and for `migrate --dry-run`. */
export function analysisLine(result: AnalyzeResult): string {
  return (
    `${chalk.bold("Analysis:")} ` +
    `${result.flowCount} flow(s), ${result.totalElements} element(s) inspected.`
  );
}

export async function analyzeCommand(
  path: string,
  opts: AnalyzeOptions,
): Promise<void> {
  const config = await loadConfig(opts.config ?? "./muleforge.config.yaml");
  const result = await runCore({
    from: path,
    to: undefined,
    config,
    flags: { dryRun: true },
  });
  console.log(analysisLine(result));
  // TODO: pretty-print the per-element decisions; write to opts.output if set.
}
