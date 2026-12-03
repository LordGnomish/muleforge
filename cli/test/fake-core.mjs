#!/usr/bin/env node
// Stands in for the muleforge-core binary in the CLI tests. It reads the
// request on its standard input and answers with what the real binary was
// recorded to answer for that method (core/tests/fixtures/answers/), on one
// line and after the lines `git` writes when a project is emitted, as the
// real binary does. MULEFORGE_FAKE_ANSWER, when set, is answered instead.

import { readFileSync } from "node:fs";

const request = JSON.parse(readFileSync(0, "utf8"));
const recorded = new URL(
  `../../core/tests/fixtures/answers/${request.method}.json`,
  import.meta.url,
);
const { answer } = JSON.parse(readFileSync(recorded, "utf8"));

if (request.method === "migrate") {
  console.log("Initialized empty Git repository in /output/.git/");
  console.log("[main (root-commit) 0000000] chore: initial migration via MuleForge");
}
console.log(process.env.MULEFORGE_FAKE_ANSWER ?? JSON.stringify(answer));
