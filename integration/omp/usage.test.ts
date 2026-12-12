import { expect, test } from 'bun:test';
import type { UsageReport } from '@oh-my-pi/pi-ai/usage';
import { ompAllowances } from './usage.ts';
import type { UsageWindow } from '../shared/usage.ts';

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

const banked = (resetCredits: unknown, metadata: Record<string, unknown> = {}, fetchedAt = 1900000000000): UsageWindow[] => {
  const native = report(metadata, 34);
  native.fetchedAt = fetchedAt;
  native.resetCredits = resetCredits as UsageReport['resetCredits'];
  return ompAllowances([native]).get('anthropic')![0].observation.windows as UsageWindow[];
};
const earlyExpiry = 2001000000000;
const lateExpiry = 2002000000000;
const iso = (instant: number): string => new Date(instant).toISOString();
const saved = {
  availableCount: 4, redeemableCount: 0, eligible: true, reason: 'cooldown',
  nextCreditId: 'late', cooldownUntil: iso(2000000000000),
  credits: [
    { id: 'late', title: 'Native grant', program: 'native-program', remainingCount: 1,
      expiresAt: iso(lateExpiry), status: 'unavailable', usable: false, requiresLimit: true,
      clears: ['anthropic:5h'], blocking: ['anthropic:7d'], usedFractions: { 'anthropic:5h': 0.34 } },
    { id: 'early', remainingCount: 3, expiresAt: iso(earlyExpiry), status: 'paused', usable: false },
    { id: 'spent', remainingCount: 0, expiresAt: iso(earlyExpiry - 1000), status: 'redeemed' },
    { id: 'expired', remainingCount: 8, expiresAt: iso(earlyExpiry - 2000), status: 'expired' },
  ],
};

test('one scoped banked inventory retains exact count and earliest expiry independently of redemption and quota refill', () => {
  const windows = banked(saved, { accountId: 'native-account', orgId: 'native-org' });
  const inventories = windows.filter(window => window.unit.kind === 'resets');
  expect(inventories).toEqual([expect.objectContaining({
    unit: { kind: 'resets' }, used: null, remaining: 4, limit: null,
    resets_at_ms: null, duration_seconds: null, next_expiry_at_ms: earlyExpiry, limited: null,
  })]);
  expect(windows.find(window => window.label === 'Five hour')).toMatchObject({
    resets_at_ms: 2000000000000, remaining: null,
  });
  expect(windows.some(window => window.label === 'Redeemable resets')).toBe(false);
  const details = inventories[0].notes!.join('\n');
  for (const value of ['Redeemable resets: 0', `Redemption cooldown: ${saved.cooldownUntil}`,
    'Organization: native-org', 'Native grant', 'native-program', 'paused', iso(earlyExpiry),
    'anthropic:5h', 'anthropic:7d', '0.34', 'requires exhausted limit: true']) expect(details).toContain(value);
});

test('Codex listing records count as single resets only when they cover the native balance', () => {
  const credits = [
    { expiresAt: iso(lateExpiry) },
    { status: 'available', expiresAt: iso(earlyExpiry) },
  ];
  const inventory = (availableCount: number, listed: typeof credits) => {
    const native: UsageReport = {
      provider: 'openai-codex', fetchedAt: 1900000000000, limits: [],
      resetCredits: { availableCount, credits: listed },
    };
    const [account] = ompAllowances([native]).get('openai-codex')!;
    return (account.observation.windows as UsageWindow[])[0];
  };
  expect(inventory(1, credits.slice(0, 1))).toMatchObject({
    unit: { kind: 'resets' }, remaining: 1, next_expiry_at_ms: lateExpiry, resets_at_ms: null,
  });
  expect(inventory(2, credits)).toMatchObject({ remaining: 2, next_expiry_at_ms: earlyExpiry });
  expect(inventory(3, credits)).toMatchObject({ remaining: 3, next_expiry_at_ms: null });
  expect(inventory(2, [credits[0], { ...credits[1], status: 'redeemed' }])).toMatchObject({
    remaining: 2, next_expiry_at_ms: null,
  });
});

test('zero, unknown and malformed banked counts never become a fabricated balance or refill', () => {
  for (const [value, expected] of [[0, 0], [undefined, null], [null, null], [-1, null], [0.5, null],
    [NaN, null], [Infinity, null], [Number.MAX_SAFE_INTEGER + 1, null], ['4', null]] as const) {
    const inventory = banked({ ...saved, availableCount: value }).find(window => window.unit.kind === 'resets')!;
    expect(inventory).toMatchObject({
      remaining: expected, used: null, limit: null, resets_at_ms: null, duration_seconds: null, next_expiry_at_ms: null,
    });
  }
});

test('aggregate expiry is unknown when native credit counts or date coverage do not establish the earliest deadline', () => {
  for (const credits of [
    undefined, [], saved.credits.slice(0, 1),
    [{ remainingCount: 4 }],
    [{ expiresAt: iso(earlyExpiry) }],
    [{ remainingCount: 0.5, expiresAt: iso(earlyExpiry) }],
    [{ remainingCount: 4, expiresAt: 'not-an-instant' }],
    [{ remainingCount: 4, expiresAt: '2033' }],
    [{ remainingCount: 4, expiresAt: 2001000000000 }],
    [{ remainingCount: 1, expiresAt: iso(earlyExpiry) }, { remainingCount: 3 }],
  ]) {
    const inventory = banked({ ...saved, credits }).find(window => window.unit.kind === 'resets')!;
    expect(inventory.remaining).toBe(4);
    expect(inventory.next_expiry_at_ms).toBeNull();
    expect(inventory.resets_at_ms).toBeNull();
  }
});

test('elapsed native expiry does not spend saved resets when the enclosing report is newer', () => {
  const inventory = banked(saved, {}, lateExpiry + 100000).find(window => window.unit.kind === 'resets')!;
  expect(inventory).toMatchObject({ remaining: 4, next_expiry_at_ms: earlyExpiry, resets_at_ms: null });
});

test('separately scoped inventories stay independent and only normalized native credit fields are disclosed', () => {
  const first = report({ accountId: 'same-account', orgId: 'org-a' }, 34);
  first.resetCredits = saved;
  const second = report({ accountId: 'same-account', orgId: 'org-b' }, 65);
  second.resetCredits = { availableCount: 2, credits: [{ remainingCount: 2, expiresAt: iso(lateExpiry),
    accessToken: 'must-not-leak' }] } as UsageReport['resetCredits'];
  Object.defineProperty(second.resetCredits, 'raw', { get() { throw new Error('raw reset data inspected'); } });
  const accounts = ompAllowances([first, second]).get('anthropic')!;
  const inventories = (accounts[0].observation.windows as UsageWindow[]).filter(window => window.unit.kind === 'resets');
  expect(inventories).toMatchObject([
    { remaining: 4, next_expiry_at_ms: earlyExpiry, notes: expect.arrayContaining(['Organization: org-a']) },
    { remaining: 2, next_expiry_at_ms: lateExpiry, notes: expect.arrayContaining(['Organization: org-b']) },
  ]);
  expect(new Set(inventories.map(window => window.id)).size).toBe(2);
  expect(JSON.stringify(accounts)).not.toContain('must-not-leak');
});

test('known credential aliases retain each quantity timestamp and banked listing age remains unknown', () => {
  const first = report({ credentialId: 17, accountId: 'native-account' }, 20);
  first.fetchedAt = 1000;
  first.limits = first.limits.filter(limit => limit.id === 'five-hour');
  const second = report({ credentialId: 18, accountId: 'native-account' }, 40);
  second.fetchedAt = 2000;
  second.limits = second.limits.filter(limit => limit.id === 'spend');
  const [account] = ompAllowances([first, second]).get('anthropic')!;
  const windows = account.observation.windows as UsageWindow[];
  expect(account.observed_at_ms).toBe(1000);
  expect(windows.find(window => window.label === 'Five hour')!.observed_at_ms).toBe(1000);
  expect(windows.find(window => window.id === 'spend')!.observed_at_ms).toBe(2000);
  expect(banked({ ...saved, availableCount: 2, credits: [
    { remainingCount: 2, expiresAt: iso(earlyExpiry) },
  ] }).find(window => window.unit.kind === 'resets')!.observed_at_ms).toBe(0);
});

test('a quantity-less reset window cannot borrow the newer account receipt time', () => {
  const measured = report({ credentialId: 17, accountId: 'native-account' }, 20);
  measured.fetchedAt = 1000;
  measured.limits = measured.limits.filter(limit => limit.id === 'five-hour');
  const metadata = report({ credentialId: 19, accountId: 'native-account' }, 0);
  metadata.fetchedAt = 3000;
  metadata.limits = [{
    id: 'metadata-only', label: 'Metadata only', scope: { provider: 'anthropic' },
    amount: { unit: 'percent' }, window: { id: 'reset', label: 'Reset metadata', resetsAt: 2000000000000 },
  }];
  const [account] = ompAllowances([measured, metadata]).get('anthropic')!;
  const windows = account.observation.windows as UsageWindow[];
  expect(windows.find(window => window.label === 'Five hour')!.observed_at_ms).toBe(1000);
  expect(windows.find(window => window.label === 'Metadata only')).toMatchObject({
    used: null, remaining: null, limit: null, observed_at_ms: 0,
  });
});
