import type { Json, NativeCallbacks } from './native.ts';

const STATE = Symbol.for('bkpr.native.usage');
const MAX_WINDOWS = 64;
const MAX_ACCOUNTS = 32;

type Window = {
  id: string; label: string; unit: Json; used: number | null; remaining: number | null;
  limit: number | null; resets_at_ms: number | null; duration_seconds: number | null;
};
type Observation = { account: Json; observed_at_ms: number; observation: Json };
type State = {
  launch: string; sequence: number; accounts: Map<string, Observation>;
  active: Json[]; retire?: () => void;
};

/** Passive native selection and response observation for one extension instance. */
export interface UsageCollector {
  /** Publish the native selected provider without guessing an account. */
  select(provider: unknown): void;
  /** Observe existing response metadata without making a provider request. */
  response(headers: Record<string, string>): void;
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
  limit: number | null, resets_at_ms: number | null, duration_seconds: number | null): Window {
  return { id, label, unit, used, remaining, limit, resets_at_ms, duration_seconds };
}

/** Project existing native response headers only; never fetch or inspect credentials. */
export function responseAllowances(headers: Record<string, string>): Map<string, Window[]> {
  const normalized: Record<string, string> = Object.create(null);
  for (const [key, value] of Object.entries(headers)) {
    const name = key.toLowerCase();
    if (typeof value === 'string' && /^(?:anthropic-ratelimit-(?:unified-[a-z0-9_]+-(?:utilization|reset)|(?:requests|tokens|input-tokens|output-tokens)-(?:limit|remaining|reset))|x-codex-(?:primary|secondary)-(?:used-percent|window-minutes|reset-at))$/.test(name)) {
      normalized[name] = value;
    }
  }
  const reports = new Map<string, Window[]>();
  const add = (provider: string, value: Window): void => {
    let windows = reports.get(provider);
    if (!windows) reports.set(provider, windows = []);
    if (windows.length >= MAX_WINDOWS) throw new Error('native usage window capacity exceeded');
    windows.push(value);
  };
  for (const key of Object.keys(normalized)) {
    const unified = /^anthropic-ratelimit-unified-([a-z0-9_]+)-utilization$/.exec(key);
    if (unified) {
      const used = number(normalized[key]);
      if (used !== null) {
        const id = unified[1];
        add('anthropic', window(`unified:${id}`, id, { kind: 'fraction' }, used, null, null,
          instant(number(normalized[`anthropic-ratelimit-unified-${id}-reset`]), 1000), null));
      }
      continue;
    }
    const count = /^anthropic-ratelimit-(requests|tokens|input-tokens|output-tokens)-remaining$/.exec(key);
    if (count) {
      const remaining = number(normalized[key], true);
      if (remaining !== null) {
        const id = count[1];
        const reset = Date.parse(normalized[`anthropic-ratelimit-${id}-reset`] ?? '');
        add('anthropic', window(`api:${id}`, id, { kind: id === 'requests' ? 'requests' : 'tokens' }, null, remaining,
          number(normalized[`anthropic-ratelimit-${id}-limit`]), Number.isSafeInteger(reset) && reset >= 0 ? reset : null, null));
      }
      continue;
    }
    const codex = /^x-codex-(primary|secondary)-used-percent$/.exec(key);
    if (codex) {
      const used = number(normalized[key]);
      if (used !== null) {
        const id = codex[1];
        const minutes = number(normalized[`x-codex-${id}-window-minutes`]);
        const duration = instant(minutes, 60);
        add('openai-codex', window(id, id, { kind: 'fraction' }, used / 100, null, null,
          instant(number(normalized[`x-codex-${id}-reset-at`]), 1000), duration && duration > 0 ? duration : null));
      }
    }
  }
  return reports;
}

function account(provider: string): Json {
  return { provider_id: provider, provider_name: provider === 'anthropic' ? 'Anthropic' : provider === 'openai-codex' ? 'OpenAI Codex' : provider,
    account_id: null, account_label: null };
}

/** Launch-wide full snapshots survive native extension reloads without replaying reports. */
export function createUsageCollector(native: NativeCallbacks, warn: () => void): UsageCollector {
  const launch = native.environment.BKPR_CAPTURE_LAUNCH_ID;
  if (!launch) throw new Error('native usage collector has no launch identity');
  const runtime = globalThis as typeof globalThis & { [STATE]?: State };
  let state = runtime[STATE];
  if (!state || state.launch !== launch) {
    state?.retire?.();
    state = { launch, sequence: 0, accounts: new Map(), active: [] };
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
    pending = { sequence: ++current.sequence, accounts: [...current.accounts.values()], active: current.active };
    void flush();
  };
  const remember = (provider: string, observation: Observation): void => {
    if (!current.accounts.has(provider) && current.accounts.size >= MAX_ACCOUNTS) throw new Error('native usage account capacity exceeded');
    current.accounts.set(provider, observation);
  };
  return {
    select(provider) {
      if (failed || lifetime.signal.aborted) return;
      if (typeof provider !== 'string' || !provider || Buffer.byteLength(provider) > 256 || /[\u0000-\u001f\u007f]/u.test(provider)) provider = undefined;
      const selected = typeof provider === 'string' ? [{ provider_id: provider, account_id: null }] : [];
      if (JSON.stringify(selected) === JSON.stringify(current.active)) return;
      current.active = selected;
      try {
        if (typeof provider === 'string' && !current.accounts.has(provider)) remember(provider, {
          account: account(provider), observed_at_ms: Date.now(),
          observation: { state: 'unavailable', reason: 'No passive native allowance observation' },
        });
        publish();
      } catch { fail(); }
    },
    response(headers) {
      if (failed || lifetime.signal.aborted) return;
      try {
        const reports = responseAllowances(headers);
        if (!reports.size) return;
        const observed_at_ms = Date.now();
        for (const [provider, windows] of reports) remember(provider, { account: account(provider), observed_at_ms,
          observation: { state: 'available', source_at_ms: null, windows } });
        publish();
      } catch { fail(); }
    },
    close,
  };
}
