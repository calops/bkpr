import { expect, test } from 'bun:test';
import { mkdtemp, writeFile, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { randomUUID } from 'node:crypto';
import { setImmediate as nextTurn } from 'node:timers/promises';
import { createNativeCallbacks, type Json, type NativeCallbacks } from './native.ts';
import { createUsageCollector, responseAllowances, type UsageCollector } from './usage.ts';

function fixture(send: NativeCallbacks['usage'] = async report => ({ accepted: true, sequence: report.sequence })) {
  const reports: Json[] = [];
  const warnings: string[] = [];
  const native: NativeCallbacks = {
    program: '/private/bkpr', environment: { BKPR_CAPTURE_LAUNCH_ID: randomUUID() },
    fact: async () => { throw new Error('usage must not bind or submit prompts'); },
    event: async () => { throw new Error('usage must not publish semantic status'); },
    request: async () => { throw new Error('usage must not request native or provider data'); },
    usage: async (report, signal) => { reports.push(structuredClone(report)); return send(report, signal); },
  };
  return { native, reports, warnings, open: () => createUsageCollector(native, () => warnings.push('publication failed')) };
}

const codex = (used: number) => ({
  'x-codex-primary-used-percent': String(used),
  'x-codex-primary-window-minutes': '300',
  'x-codex-primary-reset-at': '2000000000',
  'x-codex-secondary-used-percent': '82',
  'x-codex-secondary-window-minutes': '10080',
  'x-codex-secondary-reset-at': '2000500000',
});

test('native header windows retain fractions, counts, independent resets and unknown metadata', () => {
  const windows = responseAllowances({
    'Anthropic-Ratelimit-Unified-5h-Utilization': '0.37',
    'anthropic-ratelimit-unified-5h-reset': '2000000000',
    'anthropic-ratelimit-unified-7d-utilization': '1.04',
    'anthropic-ratelimit-unified-7d_oi-utilization': '0',
    'anthropic-ratelimit-requests-limit': '50',
    'anthropic-ratelimit-requests-remaining': '11',
    'anthropic-ratelimit-requests-reset': '2033-05-18T03:33:20Z',
    'anthropic-ratelimit-tokens-remaining': 'NaN',
    authorization: 'DO_NOT_PUBLISH',
  }).get('anthropic')!;
  expect(windows).toEqual([
    { id: 'unified:5h', label: '5h', unit: { kind: 'fraction' }, used: 0.37, remaining: null, limit: null,
      resets_at_ms: 2000000000000, duration_seconds: null },
    { id: 'unified:7d', label: '7d', unit: { kind: 'fraction' }, used: 1.04, remaining: null, limit: null,
      resets_at_ms: null, duration_seconds: null },
    { id: 'unified:7d_oi', label: '7d_oi', unit: { kind: 'fraction' }, used: 0, remaining: null, limit: null,
      resets_at_ms: null, duration_seconds: null },
    { id: 'api:requests', label: 'requests', unit: { kind: 'requests' }, used: null, remaining: 11, limit: 50,
      resets_at_ms: 2000000000000, duration_seconds: null },
  ]);
  expect(responseAllowances({ 'x-codex-primary-used-percent': 'Infinity' }).size).toBe(0);
  const unused = { 'x-codex-secondary-used-percent': '0', 'x-codex-secondary-window-minutes': '0' };
  expect(responseAllowances(unused).size).toBe(0);
  expect(responseAllowances({ ...unused, 'x-codex-secondary-reset-at': '2000000000' }).size).toBe(1);
  expect(responseAllowances({ ...unused, 'x-codex-secondary-window-minutes': '300' }).size).toBe(1);
  expect(responseAllowances({ ...unused, 'x-codex-secondary-used-percent': '1' }).size).toBe(1);
  expect(responseAllowances(codex(31)).get('openai-codex')![0]).toMatchObject({ used: 0.31, duration_seconds: 18000 });
  expect(responseAllowances({
    'anthropic-ratelimit-requests-limit': '0', 'anthropic-ratelimit-requests-remaining': '-2',
  }).get('anthropic')![0]).toMatchObject({ remaining: -2, limit: 0 });
  expect(responseAllowances({ 'anthropic-ratelimit-requests-limit': '0' }).get('anthropic')).toMatchObject([
    { used: null, remaining: null, limit: 0 },
  ]);
  expect(responseAllowances({ 'anthropic-ratelimit-unified-5h-reset': '2000000000' }).get('anthropic')).toMatchObject([
    { used: null, resets_at_ms: 2000000000000 },
  ]);
});

test('coalesced snapshots preserve observations independently of selection and extension reload', async () => {
  const first = Promise.withResolvers<Json>();
  const item = fixture(async report => report.sequence === 1 ? first.promise : { accepted: true, sequence: report.sequence });
  const collector = item.open();
  collector.select('openai-codex');
  collector.response(codex(21));
  collector.response(codex(22));
  expect(item.reports).toHaveLength(1);
  first.resolve({ accepted: true, sequence: 1 });
  await nextTurn();
  expect(item.reports.map(report => report.sequence)).toEqual([1, 3]);
  const observed = structuredClone((item.reports[1].accounts as Json[])[0]);
  collector.select('anthropic');
  await nextTurn();
  expect((item.reports.at(-1)!.accounts as Json[]).find(row => (row.account as Json).provider_id === 'openai-codex')).toEqual(observed);
  const replacement = item.open();
  const previous = item.reports.at(-1)!.sequence as number;
  replacement.select('openai-codex');
  collector.response(codex(99));
  replacement.response(codex(23));
  await nextTurn();
  expect(item.reports.at(-1)!.sequence).toBe(previous + 2);
  const account = (item.reports.at(-1)!.accounts as Json[]).find(row => (row.account as Json).provider_id === 'openai-codex')!;
  expect(account.account).toMatchObject({ account_id: null, account_label: null });
  expect((account.observation as Json).windows).toMatchObject([{ used: 0.23 }, { used: 0.82 }]);
  expect(item.warnings).toEqual([]);
  replacement.close();
});

test('rejected or ambiguous publication disables the instance without replay', async () => {
  const item = fixture(async () => { throw new Error('possible acceptance before disconnect'); });
  const collector = item.open();
  collector.response(codex(21));
  await nextTurn();
  collector.response(codex(22));
  collector.select('anthropic');
  await nextTurn();
  expect(item.reports).toHaveLength(1);
  expect(item.warnings).toEqual(['publication failed']);
  collector.close();
});

test('native callback publishes allowance JSON through an isolated offline helper only', async () => {
  const directory = await mkdtemp(join(tmpdir(), 'bkpr-usage-'));
  let collector: UsageCollector | undefined;
  try {
    const program = join(directory, 'capture');
    const log = join(directory, 'reports.jsonl');
    await writeFile(program, `#!${process.execPath}\nimport { readFileSync, appendFileSync } from 'node:fs';\nif (process.argv.slice(2).join(' ') !== 'capture usage --stdin') process.exit(2);\nconst report = JSON.parse(readFileSync(0, 'utf8'));\nappendFileSync(${JSON.stringify(log)}, JSON.stringify(report) + '\\n');\nconsole.log(JSON.stringify({accepted:true,sequence:report.sequence}));\n`, { mode: 0o700 });
    const native = createNativeCallbacks('pi', {
      BKPR_CAPTURE_HARNESS: 'pi', BKPR_CAPTURE_PROGRAM: program, BKPR_CAPTURE_LAUNCH_ID: randomUUID(),
    })!;
    const completed = Promise.withResolvers<void>();
    const publish = native.usage;
    native.usage = async (report, signal) => {
      const receipt = await publish(report, signal);
      if ((report.accounts as Json[]).some(account => (account.observation as Json).state === 'available')) completed.resolve();
      return receipt;
    };
    collector = createUsageCollector(native, () => completed.reject(new Error('offline native publication failed')));
    collector.select('openai-codex');
    collector.response({ ...codex(34), authorization: 'NEVER_FORWARD_THIS' });
    await completed.promise;
    const reports = (await readFile(log, 'utf8')).trim().split('\n').map(line => JSON.parse(line));
    expect(reports.at(-1)).toMatchObject({ accounts: [{ account: { provider_id: 'openai-codex', account_id: null },
      observation: { state: 'available', windows: [{ used: 0.34, resets_at_ms: 2000000000000 }, { used: 0.82 }] } }] });
    expect(JSON.stringify(reports)).not.toContain('NEVER_FORWARD_THIS');
  } finally {
    collector?.close();
    await rm(directory, { recursive: true, force: true });
  }
});

test('complete native snapshots and independent unattributed headers do not overwrite or misattribute one another', async () => {
  const item = fixture();
  const collector = item.open();
  collector.select('anthropic', { account_id: 'native-account', local_id: '17' });
  collector.snapshot(new Map([['anthropic', [{
    account: { provider_id: 'anthropic', provider_name: 'Anthropic', account_id: 'native-account', account_label: null, local_id: '17' },
    observed_at_ms: 1234, observation: { state: 'available', source_at_ms: 1234,
      windows: [{ id: 'native-cap', label: 'Native cap', unit: { kind: 'requests' }, used: null, remaining: null, limit: 20,
        resets_at_ms: null, duration_seconds: null }] },
  }]]]));
  collector.response({ 'anthropic-ratelimit-unified-5h-utilization': '0.21' });
  await nextTurn();
  const rows = item.reports.at(-1)!.accounts as Json[];
  expect(rows.find(row => (row.account as Json).account_id === 'native-account')).toMatchObject({
    observed_at_ms: 1234, observation: { windows: [{ id: 'native-cap', used: null, limit: 20 }] },
  });
  const unknown = rows.find(row => (row.account as Json).account_id === null)!;
  expect(unknown).toMatchObject({ observation: { windows: [{ used: 0.21 }] } });
  expect(item.reports.at(-1)!.active).toEqual([{ provider_id: 'anthropic', account_id: 'native-account', local_id: '17' }]);
  collector.snapshot(new Map());
  await nextTurn();
  expect(item.reports.at(-1)!.accounts).toEqual([unknown]);
  collector.close();
});

test('native quantity ages survive receipts, focus and reload while reset-only headers stay unknown', async () => {
  const item = fixture();
  const collector = item.open();
  collector.snapshot(new Map([['anthropic', [{
    account: { provider_id: 'anthropic', provider_name: 'Anthropic', account_id: 'native-account', account_label: null },
    observed_at_ms: 9000,
    observation: { state: 'available', source_at_ms: 8000, windows: [
      { id: 'quota', label: 'Quota', unit: { kind: 'fraction' }, used: 0.2, remaining: null, limit: null,
        resets_at_ms: null, duration_seconds: null, observed_at_ms: 1000 },
      { id: 'banked', label: 'Banked', unit: { kind: 'resets' }, used: null, remaining: 4, limit: null,
        resets_at_ms: null, duration_seconds: null, observed_at_ms: 0 },
    ] },
  }]]]));
  await nextTurn();
  collector.select('anthropic', { account_id: 'native-account' });
  await nextTurn();
  const replacement = item.open();
  replacement.select('anthropic', { account_id: 'native-account' });
  replacement.response({ 'anthropic-ratelimit-unified-5h-reset': '2000000000' });
  await nextTurn();
  const accounts = item.reports.at(-1)!.accounts as Json[];
  const known = accounts.find(row => (row.account as Json).account_id === 'native-account')!;
  expect(known).toMatchObject({ observed_at_ms: 9000, observation: { source_at_ms: 8000,
    windows: [{ used: 0.2, observed_at_ms: 1000 }, { remaining: 4, observed_at_ms: 0 }] } });
  const headers = accounts.find(row => (row.account as Json).account_id === null)!;
  expect(headers).toMatchObject({ observation: { windows: [{ used: null, observed_at_ms: 0 }] } });
  replacement.close();
});
