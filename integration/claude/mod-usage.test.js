import { expect, test } from 'bun:test';
import { setImmediate as nextTurn } from 'node:timers/promises';
import { registerUsage, usageWindows } from './mod-usage.js';

test('Claude keeps each allowance, independent resets and spend overage', () => {
  expect(usageWindows([
    { kind: 'five_hour', percentUsed: 34, resetsAt: '2026-12-10T15:19:18.000Z' },
    { kind: 'seven_day', percentUsed: 65, resetsAt: '2026-12-11T15:19:18.000Z' },
    { kind: 'spend_limit', percentUsed: 126 },
    { kind: 'native_extra', percentUsed: 0 },
  ])).toMatchObject([
    { id: 'five_hour', used: 0.34, resets_at_ms: Date.UTC(2026, 11, 10, 15, 19, 18), duration_seconds: 18_000 },
    { id: 'seven_day', used: 0.65, resets_at_ms: Date.UTC(2026, 11, 11, 15, 19, 18), duration_seconds: 604_800 },
    { id: 'spend_limit', used: 1.26, resets_at_ms: null, duration_seconds: null },
    { id: 'native_extra', used: 0, resets_at_ms: null, duration_seconds: null },
  ]);
  expect(usageWindows([])).toEqual([]);
});

function fixture(publish = async () => ({ exitCode: 0 })) {
  const launch = crypto.randomUUID();
  const reports = [];
  let version = 0;
  let value;
  const host = {
    env: { get: async () => '/fixture/capture.json' },
    process: { run: async (argv, options) => {
      if (argv[2] === 'usage-context') return { exitCode: 0, stdout: JSON.stringify({ launch_id: launch }) };
      reports.push(JSON.parse(options.stdin));
      return publish();
    } },
    state: {
      get: async () => ({ value, version }),
      set: async (_, next, { ifVersion }) => {
        if (ifVersion !== version) return { isSet: false, version };
        value = next;
        return { isSet: true, version: ++version };
      },
    },
    session: { usage: async () => ({ rateLimits: [{ kind: 'five_hour', percentUsed: 34 }] }) },
    ui: { log: async () => {} },
  };
  return {
    reports,
    load() {
      const hooks = new Map();
      registerUsage((event, matcher, hook) => hooks.set(event, hook ?? matcher), '/fixture/bkpr');
      return async (event, data = {}) => {
        hooks.get(event)(host, data, () => {});
        if (event === 'session.end' && data.reason === 'clear') {
          value = undefined;
          version = 0;
        }
        await nextTurn();
      };
    },
  };
}

test('cached quotas stay unknown-age until measured, and reload fences old writers', async () => {
  const { reports, load } = fixture();
  const first = load();
  await first('session.start');
  expect(reports[0].accounts[0].observed_at_ms).toBe(0);
  const measured = percentUsed => ({ changed: ['rateLimits'], rateLimits: [{ kind: 'five_hour', percentUsed }] });
  await first('session.measure', { ...measured(95), changed: ['context', 'cost'] });
  expect(reports).toHaveLength(1);
  await first('session.measure', measured(34));
  expect(reports[1].accounts[0].observed_at_ms).toBeGreaterThan(0);
  const replacement = load();
  await replacement('session.start');
  await replacement('session.measure', measured(34));
  await first('session.measure', measured(97));
  expect(reports).toHaveLength(2);
  await replacement('session.end', { reason: 'clear' });
  await replacement('session.measure', measured(65));
  expect(reports.map(report => report.sequence)).toEqual([1, 2, 3]);
  expect(reports.at(-1).accounts[0].observation.windows[0].used).toBe(0.65);
  await replacement('session.end');
});

test('a failed publication does not replay or continue dispatching', async () => {
  const { reports, load } = fixture(async () => ({ exitCode: 1 }));
  const run = load();
  await run('session.start');
  await run('session.measure', { changed: ['rateLimits'], rateLimits: [{ kind: 'five_hour', percentUsed: 80 }] });
  expect(reports).toHaveLength(1);
});
