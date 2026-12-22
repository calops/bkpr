import type { Json, NativeCallbacks } from './native.ts';

const STATE = Symbol.for('bkpr.native.usage');
const MAX_WINDOWS = 64;
const MAX_ACCOUNTS = 32;

/** One native quota measurement; absent quantities remain unknown. */
export type UsageWindow = {
  id: string; label: string; unit: Json; used: number | null; remaining: number | null;
  limit: number | null; resets_at_ms: number | null; duration_seconds: number | null;
  notes?: string[]; limited?: boolean | null;
  next_expiry_at_ms?: number | null;
  observed_at_ms?: number | null;
};
/** Provider-supplied identity, with optional launch-local observation disambiguation. */
export type UsageAccount = {
  provider_id: string; provider_name: string; account_id: string | null;
  account_label: string | null; local_id?: string | null;
};
/** A native account observation, retaining the actual quota observation time. */
export type AccountObservation = {
  account: UsageAccount; observed_at_ms: number; observation: Json;
};
type State = {
  launch: string; sequence: number; accounts: Map<string, readonly AccountObservation[]>;
  responses: Map<string, AccountObservation>;
  /** Credential that signed each exact response; optional because an older bundle may own this state. */
  signers?: WeakMap<AccountObservation, string>;
  signed?: SignedAccounts;
  active: Json[]; retire?: () => void;
};
/**
 * The one account measured by a credential, and its windows keyed by equivalent `responseWindowKey`.
 * `null` marks an equivalent whose native scope is ambiguous, unlike a missing window.
 */
export type SignedAccount = { account: AccountObservation; windows: ReadonlyMap<string, string | null> };
/** Accounts in a snapshot by provider, then by the native credential that can sign their responses. */
export type SignedAccounts = ReadonlyMap<string, ReadonlyMap<string, SignedAccount>>;
type Selection = { account_id?: string | null; local_id?: string | null };

/** Launch-wide native selection, quota snapshots and existing response observation. */
export interface UsageCollector {
  /** Aborted on shutdown or replacement by another extension generation. */
  readonly signal: AbortSignal;
  /** Publish native selection without deriving account identity from measurements. */
  select(provider: unknown, identity?: Selection): void;
  /**
   * Atomically replace native account snapshots. A response signed by a credential in
   * `signed` updates that account's older equivalent windows and adds its other windows.
   * Every other response remains separate.
   */
  snapshot(accounts: ReadonlyMap<string, readonly AccountObservation[]>, signed?: SignedAccounts): void;
  /** Observe existing response metadata without making a provider request. */
  response(headers: Record<string, string>, signer?: { provider: string; credential: string }): void;
  /** Cancel pending publication and retire this extension instance. */
  close(): void;
}

function number(value: string | undefined, signed = false): number | null {
  if (value === undefined || !value.trim()) return null;
  const parsed = Number(value);
  return Number.isFinite(parsed) && (signed || parsed >= 0) ? parsed : null;
}

function instant(value: number | null, scale: number): number | null {
  const result = value === null ? null : value * scale;
  return result !== null && Number.isSafeInteger(result) ? result : null;
}

function window(id: string, label: string, unit: Json, used: number | null, remaining: number | null,
  limit: number | null, resets_at_ms: number | null, duration_seconds: number | null): UsageWindow {
  return { id, label, unit, used, remaining, limit, resets_at_ms, duration_seconds };
}

/** Project existing native response headers only; never fetch or inspect credentials. */
export function responseAllowances(headers: Record<string, string>): Map<string, UsageWindow[]> {
  const normalized: Record<string, string> = Object.create(null);
  for (const [key, value] of Object.entries(headers)) {
    const name = key.toLowerCase();
    if (typeof value === 'string' && /^(?:anthropic-ratelimit-(?:unified-[a-z0-9_]+-(?:utilization|reset)|(?:requests|tokens|input-tokens|output-tokens)-(?:limit|remaining|reset))|x-codex-(?:primary|secondary)-(?:used-percent|window-minutes|reset-at))$/.test(name)) {
      normalized[name] = value;
    }
  }
  const reports = new Map<string, UsageWindow[]>();
  const add = (provider: string, value: UsageWindow): void => {
    let windows = reports.get(provider);
    if (!windows) reports.set(provider, windows = []);
    if (windows.length >= MAX_WINDOWS) throw new Error('native usage window capacity exceeded');
    windows.push(value);
  };
  const seen = new Set<string>();
  for (const key of Object.keys(normalized)) {
    const unified = /^anthropic-ratelimit-unified-([a-z0-9_]+)-(?:utilization|reset)$/.exec(key);
    if (unified) {
      const id = unified[1];
      if (seen.has(`unified:${id}`)) continue;
      seen.add(`unified:${id}`);
      const used = number(normalized[`anthropic-ratelimit-unified-${id}-utilization`]);
      const reset = instant(number(normalized[`anthropic-ratelimit-unified-${id}-reset`]), 1000);
      if (used !== null || reset !== null) add('anthropic', window(`unified:${id}`, id, { kind: 'fraction' }, used, null, null, reset, null));
      continue;
    }
    const count = /^anthropic-ratelimit-(requests|tokens|input-tokens|output-tokens)-(?:limit|remaining|reset)$/.exec(key);
    if (count) {
      const id = count[1];
      if (seen.has(`api:${id}`)) continue;
      seen.add(`api:${id}`);
      const remaining = number(normalized[`anthropic-ratelimit-${id}-remaining`], true);
      const limit = number(normalized[`anthropic-ratelimit-${id}-limit`]);
      const parsed = Date.parse(normalized[`anthropic-ratelimit-${id}-reset`] ?? '');
      const reset = Number.isSafeInteger(parsed) && parsed >= 0 ? parsed : null;
      if (remaining !== null || limit !== null || reset !== null) {
        add('anthropic', window(`api:${id}`, id, { kind: id === 'requests' ? 'requests' : 'tokens' }, null, remaining, limit, reset, null));
      }
      continue;
    }
    const codex = /^x-codex-(primary|secondary)-(?:used-percent|window-minutes|reset-at)$/.exec(key);
    if (codex) {
      const id = codex[1];
      if (seen.has(`codex:${id}`)) continue;
      seen.add(`codex:${id}`);
      const used = number(normalized[`x-codex-${id}-used-percent`]);
      const reset = instant(number(normalized[`x-codex-${id}-reset-at`]), 1000);
      const value = instant(number(normalized[`x-codex-${id}-window-minutes`]), 60);
      const duration = value !== null && value > 0 ? value : null;
      // Codex sends an unused slot as 0% without a duration or reset; its own client ignores it too.
      if (used === 0 && duration === null && !reset) continue;
      if (used !== null || reset !== null || duration !== null) {
        add('openai-codex', window(id, id, { kind: 'fraction' }, used === null ? null : used / 100, null, null, reset, duration));
      }
    }
  }
  return reports;
}

function providerId(value: unknown): value is string {
  if (typeof value !== 'string' || value.length === 0 || value.length > 256 || /[\u0000-\u001f\u007f]/u.test(value)) return false;
  let bytes = 0;
  for (let index = 0; index < value.length; index++) {
    const point = value.codePointAt(index)!;
    bytes += point < 0x80 ? 1 : point < 0x800 ? 2 : point <= 0xffff ? 3 : 4;
    if (point > 0xffff) index++;
  }
  return bytes <= 256;
}
/** Identity of a response window; its duration is part of what the native slot measures. */
export function responseWindowKey(id: string, duration_seconds: number | null): string {
  return JSON.stringify([id, duration_seconds]);
}

/** Add a signed response to its account without dropping any measurement, or refuse. */
function projectResponse(target: SignedAccount, response: AccountObservation): AccountObservation | undefined {
  const windows = [...target.account.observation.windows as UsageWindow[]];
  for (const value of response.observation.windows as UsageWindow[]) {
    const native = target.windows.get(responseWindowKey(value.id, value.duration_seconds));
    if (native === null) return;
    const index = native === undefined ? -1 : windows.findIndex(window => window.id === native);
    if (index < 0) {
      if (windows.length >= MAX_WINDOWS || windows.some(window => window.id === value.id)) return;
      windows.push(value);
      continue;
    }
    const previous = windows[index];
    if (value.used === null || (value.observed_at_ms ?? 0) <= (previous.observed_at_ms ?? 0)) {
      windows[index] = { ...previous, resets_at_ms: previous.resets_at_ms ?? value.resets_at_ms };
      continue;
    }
    const resets_at_ms = value.resets_at_ms ?? previous.resets_at_ms;
    windows[index] = value.used === previous.used && resets_at_ms === previous.resets_at_ms
      ? { ...previous, observed_at_ms: value.observed_at_ms }
      // Native status and remaining quantities describe the older measurement.
      : { ...previous, used: value.used, remaining: null, resets_at_ms, limited: null,
        notes: previous.notes?.filter(note => !note.startsWith('Native status: ')), observed_at_ms: value.observed_at_ms };
  }
  return { ...target.account, observation: { ...target.account.observation, windows } };
}

function account(provider: string): UsageAccount {
  return { provider_id: provider, provider_name: provider === 'anthropic' ? 'Anthropic' : provider === 'openai-codex' ? 'OpenAI Codex' : provider,
    account_id: null, account_label: null };
}

/** Publish reload-safe launch snapshots with optional native API compatibility requirements. */
export function createUsageCollector(native: Pick<NativeCallbacks, 'environment' | 'usage'>, warn: () => void,
  versionRequirement?: { minimum_version: string; actual_version: string | null }): UsageCollector {
  const launch = native.environment.BKPR_CAPTURE_LAUNCH_ID;
  if (!launch) throw new Error('native usage collector has no launch identity');
  const runtime = globalThis as typeof globalThis & { [STATE]?: State };
  let state = runtime[STATE];
  if (!state || state.launch !== launch) {
    state?.retire?.();
    state = { launch, sequence: 0, accounts: new Map(), responses: new Map(), active: [] };
    runtime[STATE] = state;
  }
  state.retire?.();
  const current = state;
  const lifetime = new AbortController();
  let pending: Json | undefined;
  let publishing = false;
  let failed = false;
  const close = (): void => {
    lifetime.abort();
    pending = undefined;
    if (current.retire === close) current.retire = undefined;
  };
  current.retire = close;
  const fail = (): void => {
    if (failed || lifetime.signal.aborted) return;
    failed = true;
    pending = undefined;
    close();
    warn();
  };
  const flush = async (): Promise<void> => {
    if (publishing || failed || lifetime.signal.aborted) return;
    publishing = true;
    try {
      while (pending && !lifetime.signal.aborted) {
        const report = pending;
        pending = undefined;
        const receipt = await native.usage(report, lifetime.signal);
        if (receipt.accepted !== true) throw new Error('native usage report not accepted');
      }
    } catch { fail(); }
    finally { publishing = false; }
  };
  const publish = (): void => {
    if (failed || lifetime.signal.aborted) return;
    if (!Number.isSafeInteger(current.sequence + 1)) { fail(); return; }
    const accounts: AccountObservation[] = [];
    const separate: AccountObservation[] = [];
    const projected = new Map<AccountObservation, AccountObservation>();
    for (const [provider, response] of current.responses) {
      const signer = current.signers?.get(response);
      const target = signer === undefined ? undefined : current.signed?.get(provider)?.get(signer);
      // An older bundle can replace the accounts without replacing `signed`.
      const row = target && current.accounts.get(provider)?.includes(target.account) ? projectResponse(target, response) : undefined;
      if (target && row) projected.set(target.account, row);
      else separate.push(response);
    }
    for (const [provider, observations] of current.accounts) {
      const independent = separate.some(row => row.account.provider_id === provider);
      for (const observation of observations) {
        if (!independent || observation.account.account_id !== null || observation.account.local_id != null) {
          accounts.push(projected.get(observation) ?? observation);
        }
      }
    }
    accounts.push(...separate);
    for (const selection of current.active) {
      const provider = selection.provider_id as string;
      if (!accounts.some(row => row.account.provider_id === provider)) accounts.push({
        account: account(provider), observed_at_ms: Date.now(),
        observation: { state: 'unavailable', reason: 'No native allowance observation' },
      });
    }
    if (accounts.length > MAX_ACCOUNTS) { fail(); return; }
    pending = { sequence: ++current.sequence, accounts, active: current.active };
    if (versionRequirement) pending.version_requirement = versionRequirement;
    void flush();
  };
  return {
    signal: lifetime.signal,
    select(provider, identity) {
      if (failed || lifetime.signal.aborted) return;
      if (!providerId(provider)) provider = undefined;
      const selected = typeof provider === 'string' ? [{ provider_id: provider, account_id: identity?.account_id ?? null,
        ...(identity?.local_id ? { local_id: identity.local_id } : {}) }] : [];
      if (JSON.stringify(selected) === JSON.stringify(current.active)) return;
      current.active = selected;
      try {
        publish();
      } catch { fail(); }
    },
    snapshot(accounts, signed) {
      if (failed || lifetime.signal.aborted) return;
      try {
        let count = 0;
        if (accounts.size > MAX_ACCOUNTS) throw new Error('native usage provider capacity exceeded');
        for (const [provider, rows] of accounts) {
          count += rows.length;
          if (count > MAX_ACCOUNTS || rows.some(row => row.account.provider_id !== provider)) {
            throw new Error('invalid native usage account snapshot');
          }
        }
        const facts = (rows: typeof accounts, targets?: SignedAccounts): string => JSON.stringify([[...rows],
          [...targets ?? []].map(([provider, credentials]) => [provider, [...credentials].map(([credential, target]) =>
            [credential, target.account.account, [...target.windows]])])]);
        if (facts(current.accounts, current.signed) === facts(accounts, signed)) return;
        current.accounts = new Map(accounts);
        current.signed = signed;
        publish();
      } catch { fail(); }
    },
    response(headers, signer) {
      if (failed || lifetime.signal.aborted) return;
      try {
        const reports = responseAllowances(headers);
        if (!reports.size) return;
        const observed_at_ms = Date.now();
        for (const [provider, windows] of reports) {
          for (const window of windows) window.observed_at_ms =
            window.used !== null || window.remaining !== null || window.limit !== null ? observed_at_ms : 0;
          const response: AccountObservation = { account: account(provider), observed_at_ms,
            observation: { state: 'available', source_at_ms: null, windows } };
          current.responses.set(provider, response);
          if (signer?.provider === provider) (current.signers ??= new WeakMap()).set(response, signer.credential);
        }
        publish();
      } catch { fail(); }
    },
    close,
  };
}
