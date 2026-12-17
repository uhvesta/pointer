#!/usr/bin/env bun
// The performance gate (docs/performance.md): compares one run of port/tools/perf/bench with the budgets of
// port/budgets.json and exits 1 when a median is over its budget by more than the metric's noise margin.
//   port/tools/perf/bench > run.tsv && bun port/tools/perf/bench-check.ts run.tsv [app] [reference app]
// `app` is the bench name of the port (default rscode). With a reference app of the same run (zed), each
// median must also stay within the reference's median times the ratio budgets.json allows for it (1 when it names
// none: as good as the reference). Both apps ran in turns on one machine, so its load cancels out.
import { readFileSync } from 'node:fs';
import { join } from 'node:path';

const [runFile, app = 'rscode', reference] = process.argv.slice(2);
if (!runFile) {
	console.error('usage: bun port/tools/perf/bench-check.ts <run.tsv> [app] [reference app]');
	process.exit(2);
}
const budgets = JSON.parse(readFileSync(process.env.BUDGETS ?? join(import.meta.dir, '../../budgets.json'), 'utf8'));
const medians = new Map<string, number>();
for (const line of readFileSync(runFile, 'utf8').split('\n').slice(1)) {
	const [name, metric, median] = line.split('\t');
	if (median) {
		medians.set(`${name} ${metric}`, Number(median));
	}
}

const failures: string[] = [];
for (const [metric, { budget, margin }] of Object.entries<{ budget: number; margin: number }>(budgets.metrics)) {
	const measured = medians.get(`${app} ${metric}`);
	if (measured === undefined) {
		failures.push(`${metric}: the run has no row for ${app}`);
		continue;
	}
	const limit = budget * (1 + margin);
	const verdict = measured > limit ? 'OVER' : 'ok';
	console.log(`${verdict}\t${metric}\t${measured}\tbudget ${budget} +${margin * 100}% = ${limit.toFixed(2)}`);
	if (measured > limit) {
		failures.push(`${metric}: ${measured} is over the budget ${budget} by more than ${margin * 100}%`);
	}
	const other = reference && medians.get(`${reference} ${metric}`);
	if (!other) {
		continue;
	}
	const ratio = budgets.against?.[reference]?.[metric] ?? 1;
	const ceiling = other * ratio * (1 + margin);
	const behind = measured > ceiling ? 'BEHIND' : 'ok';
	console.log(`${behind}\t${metric}\t${measured}\t${reference} ${other} x${ratio} +${margin * 100}% = ${ceiling.toFixed(2)}`);
	if (measured > ceiling) {
		failures.push(`${metric}: ${measured} is behind ${reference} (${other}) by more than the allowed x${ratio} +${margin * 100}%`);
	}
}
const load = medians.get(`${app} load`);
if (load !== undefined && load > budgets.max_load) {
	console.log(`note: the 1-minute load was ${load} (over ${budgets.max_load}). A time over its budget at this load is no result: run again on a quiet machine.`);
}
for (const failure of failures) {
	console.log(`FAIL ${failure}`);
}
console.log(failures.length === 0 ? 'bench-check: every metric is within its budget' : `bench-check: ${failures.length} over budget`);
process.exit(failures.length > 0 ? 1 : 0);
