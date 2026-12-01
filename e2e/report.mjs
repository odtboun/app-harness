/**
 * One way to end a suite: the human summary, a re-printed list of every failure, and a line
 * a runner can parse.
 *
 * Three things this solves, all of which bit:
 *
 *  - A failure that printed a `✗` somewhere in the middle of a stream could be scrolled past or
 *    lost between a child process's own output; the failure block is printed *last*, after
 *    everything else has settled, so the reason is always the final thing on screen.
 *  - `FAIL — 15/16` with no `✗` line anywhere is unreadable and unfalsifiable; the count and the
 *    recorded checks can no longer disagree, because both come from `results`.
 *  - A suite that dies before printing anything still has to be counted. The `RESULT` line is
 *    the contract with `scripts/run-suites.mjs`; a suite that never prints one is reported as
 *    crashed rather than silently missing from the aggregate.
 */

export function report(suite, results, failures, { exitCode } = {}) {
  const failed = results.filter((r) => !r.ok);

  // `failures` is a counter maintained by the suite; `failed` is the record. If they disagree,
  // something failed without going through `check()` — which is a bug in the suite itself.
  const inconsistent = failed.length !== failures;

  if (failed.length > 0) {
    console.log("\n\x1b[1mfailures\x1b[0m");
    for (const f of failed) {
      console.log(`\x1b[31m✗\x1b[0m ${f.name}${f.detail ? `\n    \x1b[2m${f.detail}\x1b[0m` : ""}`);
    }
  }
  if (inconsistent) {
    console.log(
      `\x1b[31m✗\x1b[0m ${suite}: ${failures} failure(s) counted but ${failed.length} recorded — ` +
        "a failure path skipped check()"
    );
  }

  const checks = results.length;
  // Trust the larger number: one of the two counters is wrong, and a gate must not round down.
  const bad = Math.max(failures, failed.length);
  const note = inconsistent ? `, ${bad - failed.length} unrecorded failure(s)` : "";
  console.log(
    `\n${bad === 0 ? "\x1b[32mPASS\x1b[0m" : "\x1b[31mFAIL\x1b[0m"} — ${suite}: ${checks - failed.length}/${checks} checks${note}`
  );
  console.log(`RESULT suite=${suite} checks=${checks} failures=${bad}`);
  process.exit(exitCode ?? (bad === 0 ? 0 : 1));
}
