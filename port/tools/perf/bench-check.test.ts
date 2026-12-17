import { expect, test } from 'bun:test';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

// The budgets of port/budgets.json, as docs/performance.md "Whole app, measured from outside" says where each comes from.
const held = { window_s: 0.66, ready_s: 2.89, cpu_s: 2.42, idle_pct: 0.5, exthost_mib: 78, quit_s: 0.13, peak_footprint_mib: 228, peak_rss_mib: 343, process_peaks_footprint_mib: 370, process_peaks_rss_mib: 701, footprint_mib: 207, rss_mib: 326, load: 3 };

function check(runs: Record<string, Record<string, number>>, ...args: string[]) {
	const dir = mkdtempSync(join(tmpdir(), 'bench-check-test-'));
	const rows = Object.entries(runs).flatMap(([app, metrics]) => Object.entries(metrics).map(([metric, median]) => `${app}\t${metric}\t${median}\t${median} `));
	writeFileSync(join(dir, 'run.tsv'), ['app\tmetric\tmedian\tsamples', ...rows].join('\n'));
	const run = Bun.spawnSync(['bun', join(import.meta.dir, 'bench-check.ts'), join(dir, 'run.tsv'), ...args]);
	rmSync(dir, { recursive: true });
	return { code: run.exitCode, out: run.stdout.toString() };
}

test('the run the budgets were taken from passes', () => {
	const { code, out } = check({ rscode: held });
	expect(out).toContain('every metric is within its budget');
	expect(code).toBe(0);
});

test('noise inside the margin passes, a regression past it fails', () => {
	expect(check({ rscode: { ...held, window_s: 0.8 } }).code).toBe(0);
	const slow = check({ rscode: { ...held, window_s: 1.2, footprint_mib: 260 } });
	expect(slow.out).toContain('FAIL window_s: 1.2 is over the budget 0.66 by more than 30%');
	expect(slow.out).toContain('FAIL footprint_mib: 260 is over the budget 207 by more than 10%');
	expect(slow.code).toBe(1);
});

test('a run without the app fails instead of passing empty', () => {
	expect(check({ other: held }).code).toBe(1);
});

test('with a reference app of the same run, a metric behind it fails', () => {
	const level = check({ rscode: held, zed: held }, 'rscode', 'zed');
	expect(level.code).toBe(0);
	const behind = check({ rscode: held, zed: { ...held, footprint_mib: 150 } }, 'rscode', 'zed');
	expect(behind.out).toContain('FAIL footprint_mib: 207 is behind zed (150) by more than the allowed x1 +10%');
	expect(behind.code).toBe(1);
});
