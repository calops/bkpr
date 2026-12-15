import { expect, test } from 'bun:test';
import type { UsageLimits } from '@opencode/schema/usage-limits';
import type { UsageWindow } from '../shared/usage.ts';
import type { Plugin } from '@opencode/plugin/tui';
import type { Json } from '../shared/native.ts';
import { createOpenCodeUsageCollector, opencodeAllowances } from './usage.ts';

const info = {
  workspace: { id: 'native-workspace', name: 'Native workspace', usageURL: 'https://billing.example.invalid/usage' },
  go: { rolling: { percent: 34, limited: true, resetsAt: 2000000000000 },
    weekly: { percent: 82, limited: false, resetsAt: 2000500000000 },
    monthly: { percent: 0, limited: false, resetsAt: 2005000000000 } },
  budgets: [{ id: 'zero', spent: 0, limit: 0, scope: 'each', per: 'set', coverage: 'all',
    models: [], vendors: [], picked: false, shared: false, resetsAt: 2005000000000 },
  { id: 'conditional', spent: 4, limit: 12, scope: 'combined', per: 'model', coverage: 'models',
    models: [{ providerID: 'native-a', modelID: 'model-one', name: 'Same label', spent: 2 },
      { providerID: 'native-b', modelID: 'model-two', name: 'Same label' }],
    vendors: ['native-vendor'], inputPriceAtLeast: 1.5, picked: true, shared: true, resetsAt: 2005000000000 }],
} as unknown as UsageLimits.Info;

test('native Go blocked state does not fabricate percent; all Console budgets and per-model caps retain exact scopes', () => {
  const accounts = opencodeAllowances(info, 1234000);
  expect(accounts.get('opencode-go')![0]).toMatchObject({ account: { account_id: null, local_id: 'native-workspace' }, observed_at_ms: 1234000,
    observation: { windows: [{ id: 'rolling', used: 0.34, limited: true, resets_at_ms: 2000000000000, duration_seconds: null },
      { id: 'weekly', used: 0.82, limited: false }, { id: 'monthly', used: 0, limited: false }] } });
  const windows = accounts.get('opencode')![0].observation.windows as UsageWindow[];
  expect(windows.find(window => window.label === 'Budget zero')).toMatchObject({ used: 0, limit: 0, remaining: null, limited: null });
  const conditional = windows.find(window => window.label === 'Budget conditional')!;
  const notes = conditional.notes!.join('\n');
  for (const qualifier of ['combined', 'model', 'native-vendor', '1.5', 'native-a/model-one', 'native-b/model-two']) expect(notes).toContain(qualifier);
  const models = windows.filter(window => window.label === 'conditional · Same label');
  expect(new Set(models.map(window => window.id)).size).toBe(2);
  expect(models).toMatchObject([{ used: 2, limit: 12, remaining: null }, { used: null, limit: 12, remaining: null }]);
});

test('a native conditional model set is retained as individual notes rather than truncated into a label', () => {
  const budget = { ...info.budgets[1], per: 'set' as const,
    models: Array.from({ length: 32 }, (_, index) => ({ providerID: 'native-provider', modelID: `model-${index}`, name: `Native model ${index}` })) };
  const accounts = opencodeAllowances({ ...info, budgets: [budget] } as UsageLimits.Info, 1234000);
  const windows = accounts.get('opencode')![0].observation.windows as UsageWindow[];
  expect(windows[0].label).toBe('Budget conditional');
  expect(windows[0].notes!.join('\n').length).toBeGreaterThan(256);
  expect(windows[0].notes!.filter(note => note.startsWith('Model: '))).toHaveLength(32);
  expect(windows[0].notes!.some(note => note.includes('native-provider/model-31'))).toBe(true);
});

test('a shared Console workspace does not identify a Go or budget account across launches', async () => {
  const location = { directory: '/fixture' };
  const measure = async (launch: string, percent: number) => {
    const received = Promise.withResolvers<Json>();
    const ctx = {
      app: { version: '2.2.7' }, location,
      client: { experimental: { usage: { limits: async () => ({
        location, data: { ...info, go: { ...info.go, rolling: { ...info.go.rolling, percent } } },
      }) } } },
      ui: { model: { current: () => ({ providerID: 'opencode-go' }) }, router: { current: () => ({ type: 'home' }) } },
    } as unknown as Plugin.Context;
    const collector = createOpenCodeUsageCollector({
      environment: { BKPR_CAPTURE_LAUNCH_ID: launch },
      usage: async value => {
        if ((value.active as { local_id?: string }[])[0]?.local_id) received.resolve(value);
        return { accepted: true };
      },
    }, ctx, () => received.reject(new Error('native usage publication failed')));
    try {
      collector.observe();
      return await received.promise;
    } finally { collector.close(); }
  };
  const first = await measure('opencode-first-member', 20);
  const second = await measure('opencode-second-member', 40);
  for (const [report, used] of [[first, 0.2], [second, 0.4]] as const) {
    expect(report.active).toEqual([{ provider_id: 'opencode-go', account_id: null, local_id: 'native-workspace' }]);
    expect(report.accounts).toMatchObject([
      { account: { account_id: null, local_id: 'native-workspace', account_label: 'Native workspace' },
        observation: { windows: [{ used }, expect.anything(), expect.anything()] } },
      { account: { account_id: null, local_id: 'native-workspace', account_label: 'Native workspace' } },
    ]);
  }
});

test('only a missing native quota API requests a version upgrade, not signed-out or failed reads', async () => {
  const location = { directory: '/fixture' };
  for (const [name, limits, reason] of [
    ['missing', undefined, 'Native OpenCode client does not expose usage limits'],
    ['signed-out', async () => ({ location }), 'Native location is not signed in to OpenCode Console'],
    ['failed', async () => { throw new Error('private fixture diagnostic'); }, 'Native OpenCode allowance query failed'],
  ] as const) {
    const received = Promise.withResolvers<Json>();
    const ctx = {
      app: { version: '2.0.0' }, location,
      client: { experimental: { usage: { limits } } },
      ui: { model: { current: () => undefined }, router: { current: () => ({ type: 'home' }) } },
    } as unknown as Plugin.Context;
    const collector = createOpenCodeUsageCollector({
      environment: { BKPR_CAPTURE_LAUNCH_ID: `opencode-version-${name}` },
      usage: async value => {
        const accounts = value.accounts as { observation: { reason?: string } }[];
        if (accounts.some(row => row.observation.reason === reason)) received.resolve(value);
        return { accepted: true };
      },
    }, ctx, () => received.reject(new Error('native usage publication failed')));
    try {
      collector.observe();
      const report = await received.promise;
      expect(report.version_requirement).toEqual(name === 'missing'
        ? { minimum_version: '2.2.7', actual_version: '2.0.0' } : undefined);
      expect(report.accounts).toMatchObject([
        { observation: { state: 'unavailable', reason } },
        { observation: { state: 'unavailable', reason } },
      ]);
    } finally { collector.close(); }
  }
});
