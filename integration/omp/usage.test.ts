import { expect, test } from 'bun:test';
import type { UsageReport } from '@oh-my-pi/pi-ai/usage';
import { ompAllowances } from './usage.ts';

const report = (metadata: Record<string, unknown>, used: number): UsageReport => ({
  provider: 'anthropic', fetchedAt: 1900000000000, metadata,
  limits: [{ id: 'five-hour', label: 'Five hour', scope: { provider: 'anthropic' },
    window: { id: '5h', label: 'Five hour', durationMs: 18000000, resetsAt: 2000000000000 },
    amount: { unit: 'percent', used, limit: 100 } },
  { id: 'weekly-opus', label: 'Weekly Opus', scope: { provider: 'anthropic', modelId: 'native-opus', orgId: 'native-org', shared: true },
    window: { id: '7d', label: 'Seven day', durationMs: 604800000, resetsAt: 2000500000000 },
    amount: { unit: 'percent', usedFraction: 0.82 }, status: 'warning', notes: ['Native model-specific quota'] },
  { id: 'spend', label: 'Spend', scope: { provider: 'anthropic' }, amount: { unit: 'usd', used: 0, limit: 0, remaining: -2 } }],
});

test('native normalized reports preserve every account/window, units, reset instants and actual cache age', () => {
  const reports = [report({ credentialId: 17, accountId: 'native-account', email: 'account@example.invalid', accessToken: 'must-not-leak' }, 34),
    report({ credentialId: 18 }, 12)];
  const accounts = ompAllowances(reports).get('anthropic')!;
  expect(accounts.map(row => row.account)).toMatchObject([
    { account_id: 'native-account', local_id: '17', account_label: 'account@example.invalid' },
    { account_id: null, local_id: '18', account_label: 'Unknown account' },
  ]);
  expect(accounts[0]).toMatchObject({ observed_at_ms: 1900000000000,
    observation: { source_at_ms: 1900000000000, windows: [
      { label: 'Five hour', used: 0.34, limit: 1, duration_seconds: 18000, resets_at_ms: 2000000000000 },
      { used: 0.82, duration_seconds: 604800, resets_at_ms: 2000500000000 },
      { id: 'spend', used: 0, limit: 0, remaining: -2, unit: { kind: 'currency', code: 'USD' } },
    ] } });
  expect(JSON.stringify(accounts)).not.toContain('must-not-leak');
});

test('pinned native reports without credential IDs retain separate unknown snapshot slots without inventing account identities', () => {
  const first = ompAllowances([report({}, 21), report({}, 43)]).get('anthropic')!;
  expect(first.map(row => row.account)).toMatchObject([
    { account_id: null, local_id: 'snapshot:0', account_label: 'Unknown account 1' },
    { account_id: null, local_id: 'snapshot:1', account_label: 'Unknown account 2' },
  ]);
  const next = ompAllowances([report({}, 57)]).get('anthropic')!;
  expect(next.map(row => row.account)).toMatchObject([{ account_id: null, local_id: 'snapshot:0', account_label: 'Unknown account' }]);
  expect((next[0].observation.windows as { label: string; used: number }[]).find(window => window.label === 'Five hour')?.used).toBe(0.57);
  expect((first[0].observation.windows as { label: string; used: number }[]).find(window => window.label === 'Five hour')?.used).toBe(0.21);
});

test('one known account retains distinct native org-conditioned caps with the same label and oldest retained value age', () => {
  const scoped = (orgId: string, fetchedAt: number, limit: number): UsageReport => ({
    provider: 'anthropic', fetchedAt, metadata: { accountId: 'native-account', orgId },
    limits: [{ id: 'requests', label: 'Same native label', scope: { provider: 'anthropic', orgId },
      amount: { unit: 'requests', limit } }],
  });
  const accounts = ompAllowances([scoped('org-a', 1000, 10), scoped('org-b', 2000, 20), scoped('org-a', 3000, 30)]).get('anthropic')!;
  expect(accounts.map(row => row.account.account_id)).toEqual(['native-account']);
  const windows = accounts[0].observation.windows as { id: string; label: string; limit: number; used: null; notes: string[] }[];
  expect(windows.map(window => window.label)).toEqual(['Same native label', 'Same native label']);
  expect(new Set(windows.map(window => window.id)).size).toBe(2);
  expect(windows.find(window => window.notes.includes('Organization: org-a'))).toMatchObject({ limit: 30, used: null });
  expect(windows.find(window => window.notes.includes('Organization: org-b'))).toMatchObject({ limit: 20, used: null });
  expect(accounts[0].observed_at_ms).toBe(2000);
});

test('explicit native fractions retain precedence without discarding absolute quota facts', () => {
  const account = ompAllowances([{ provider: 'native-provider', fetchedAt: 1234,
    limits: [{ id: 'requests', label: 'Requests', scope: { provider: 'native-provider' },
      amount: { unit: 'requests', used: 5, remaining: 5, limit: 10, usedFraction: 0.8 } }] }]).get('native-provider')![0];
  expect(account.observation).toMatchObject({ windows: [{ unit: { kind: 'fraction' }, used: 0.8, remaining: null, limit: null,
    notes: expect.arrayContaining(['Native used: 5 requests', 'Native remaining: 5 requests', 'Native limit: 10 requests']) }] });
});
