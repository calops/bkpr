import type { ExtensionContext } from '@oh-my-pi/pi-coding-agent';
import type { UsageReport } from '@oh-my-pi/pi-ai/usage';
import type { NativeCallbacks } from '../shared/native.ts';
import { createUsageCollector, responseWindowKey, type AccountObservation, type SignedAccount, type SignedAccounts, type UsageWindow } from '../shared/usage.ts';
import { createUsagePoller } from '../shared/usage-poll.ts';

const quantity = (value: unknown, signed = false): number | null =>
  typeof value === 'number' && Number.isFinite(value) && (signed || value >= 0) ? value : null;
const instant = (value: unknown): number | null =>
  typeof value === 'number' && Number.isSafeInteger(value) && value >= 0 ? value : null;
const text = (value: unknown): string | null =>
  typeof value === 'string' && value.length > 0 && value.length <= 256 && Buffer.byteLength(value) <= 256 && !/[\u0000-\u001f\u007f]/u.test(value) ? value : null;
const credentialId = (value: unknown): string | null =>
  typeof value === 'number' && Number.isSafeInteger(value) && value >= 0 ? String(value) : text(value);

const resetCount = (value: unknown): number | null =>
  typeof value === 'number' && Number.isSafeInteger(value) && value >= 0 ? value : null;
const isoInstant = (value: unknown): number | null =>
  typeof value === 'string' && /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})$/u.test(value)
    ? instant(Date.parse(value)) : null;

function appendNote(notes: string[], value: string): void {
  if (notes.length >= 256 || !text(value)) throw new Error('native usage qualifiers exceed capture bounds');
  notes.push(value);
}

function bankedResetInventory(provider: string, native: NonNullable<UsageReport['resetCredits']>,
  organization: string | null, providerNotes?: readonly string[]): UsageWindow {
  const notes: string[] = [];
  const note = (value: string): void => appendNote(notes, value);
  if (providerNotes) for (const value of providerNotes) note(value);
  if (native.eligible !== undefined) note(`Eligible: ${native.eligible}`);
  if (native.reason) note(native.reason);
  if (organization) note(`Organization: ${organization}`);
  if (native.redeemableCount !== undefined) note(`Redeemable resets: ${resetCount(native.redeemableCount) ?? 'unknown'}`);
  if (native.nextCreditId) note(`Next redemption credit: ${native.nextCreditId}`);
  if (native.cooldownUntil !== undefined) note(`Redemption cooldown: ${isoInstant(native.cooldownUntil) === null ? 'unknown' : native.cooldownUntil}`);
  note('Native API does not expose a banked-credit listing measurement time');
  const remaining = resetCount(native.availableCount);
  let covered = 0;
  let complete = native.credits !== undefined;
  let earliest: number | null = null;
  for (const [index, credit] of (native.credits ?? []).entries()) {
    const prefix = `Credit ${index + 1}`;
    for (const [key, label] of [['id', 'ID'], ['title', 'title'], ['program', 'program'], ['status', 'status']] as const) {
      if (credit[key] !== undefined) note(`${prefix} ${label}: ${credit[key]}`);
    }
    // Omp's Codex listing has one reset per available record, without a count.
    const singleCodexGrant = provider === 'openai-codex' && credit.remainingCount === undefined &&
      (credit.status ?? 'available') === 'available';
    const count = singleCodexGrant ? 1 : resetCount(credit.remainingCount);
    note(`${prefix} remaining: ${count ?? 'unknown'}`);
    for (const [key, label] of [['usable', 'usable'], ['requiresLimit', 'requires exhausted limit']] as const) {
      if (credit[key] !== undefined) note(`${prefix} ${label}: ${credit[key]}`);
    }
    for (const [key, label] of [['grantedAt', 'granted'], ['expiresAt', 'expires']] as const) {
      if (credit[key] !== undefined) note(`${prefix} ${label}: ${isoInstant(credit[key]) === null ? 'unknown' : credit[key]}`);
    }
    for (const [key, label] of [['clears', 'clears'], ['blocking', 'blocking']] as const) {
      if (credit[key]) for (const value of credit[key]) note(`${prefix} ${label}: ${value}`);
    }
    if (credit.usedFractions) for (const [id, fraction] of Object.entries(credit.usedFractions)) {
      const value = quantity(fraction);
      if (value !== null) note(`${prefix} used fraction ${id}: ${value}`);
    }
    if (credit.status === 'expired' || credit.status === 'redeemed' || count === 0) continue;
    if (count === null) { complete = false; continue; }
    covered += count;
    const expiry = isoInstant(credit.expiresAt);
    if (expiry === null) complete = false;
    else earliest = earliest === null ? expiry : Math.min(earliest, expiry);
  }
  return {
    id: organization ? JSON.stringify(['reset-credits:available', organization]) : 'reset-credits:available',
    label: 'Banked resets', unit: { kind: 'resets' }, used: null, remaining, limit: null,
    resets_at_ms: null, duration_seconds: null, limited: null, notes,
    next_expiry_at_ms: remaining !== null && remaining > 0 && complete && covered === remaining ? earliest : null,
  };
}

type NativeLimit = UsageReport['limits'][number];
const limitAccount = (report: UsageReport, limit: NativeLimit): string | null =>
  text(limit.scope.accountId) ?? text(report.metadata?.accountId);
function durationSeconds(limit: NativeLimit): number | null {
  const seconds = limit.window?.durationMs === undefined ? null : limit.window.durationMs / 1000;
  return seconds !== null && Number.isSafeInteger(seconds) && seconds > 0 ? seconds : null;
}
function limitWindowId(report: UsageReport, limit: NativeLimit): string {
  const org = limit.scope.orgId ?? text(report.metadata?.orgId);
  const windowId = limit.window?.id ?? limit.scope.windowId;
  return org || limit.scope.projectId || limit.scope.modelId || limit.scope.tier || limit.scope.sharedGroup ||
    windowId || limit.scope.windowId || limit.scope.shared !== undefined || limit.scope.provider !== report.provider
    ? JSON.stringify([limit.id, limit.scope.provider, org, limit.scope.projectId, limit.scope.modelId, limit.scope.tier,
      limit.scope.sharedGroup, limit.scope.shared, windowId, limit.scope.windowId]) : limit.id;
}

/** Project normalized native reports, never raw payloads or credential material. */
export function ompAllowances(reports: readonly UsageReport[]): Map<string, AccountObservation[]> {
  if (reports.length > 32) throw new Error('native usage account capacity exceeded');
  const providers = new Map<string, AccountObservation[]>();
  const measurements = new Map<AccountObservation, { labelAt: number; windows: Map<string, { at: number; value: UsageWindow }> }>();
  for (const [slot, report] of reports.entries()) {
    const provider = text(report.provider);
    const at = instant(report.fetchedAt);
    if (!provider || at === null || report.limits.length > 64) throw new Error('invalid native usage report');
    const metadata = report.metadata ?? {};
    const credential = credentialId(metadata.credentialId);
    const local_id = credential ?? `snapshot:${slot}`;
    const groups = new Map<string | null, UsageWindow[]>();
    const add = (account: string | null, value: UsageWindow): void => {
      let windows = groups.get(account);
      if (!windows) groups.set(account, windows = []);
      if (windows.length >= 64 || windows.some(window => window.id === value.id)) throw new Error('invalid native usage windows');
      windows.push(value);
    };
    for (const limit of report.limits) {
      const account = limitAccount(report, limit);
      const org = limit.scope.orgId ?? text(metadata.orgId);
      const id = limitWindowId(report, limit);
      const label = limit.label;
      if (!text(id) || !text(label)) throw new Error('native usage label exceeds capture bounds');
      const notes: string[] = [];
      const note = (value: string): void => appendNote(notes, value);
      for (const value of report.notes ?? []) note(value);
      for (const value of limit.notes ?? []) note(value);
      for (const [name, value] of [
        ['Provider', limit.scope.provider], ['Organization', org], ['Project', limit.scope.projectId],
        ['Model', limit.scope.modelId], ['Tier', limit.scope.tier], ['Shared quota', limit.scope.sharedGroup],
        ['Window', limit.scope.windowId], ['Native status', limit.status],
      ] as const) if (value !== undefined && value !== null) note(`${name}: ${value}`);
      if (limit.scope.shared !== undefined) note(`Shared: ${limit.scope.shared}`);
      if (limit.window) note(`Window: ${limit.window.label} (${limit.window.id})`);
      const amount = limit.amount;
      const usedFraction = quantity(amount.usedFraction);
      const remainingFraction = quantity(amount.remainingFraction, true);
      const nativeUsed = quantity(amount.used);
      const nativeRemaining = quantity(amount.remaining, true);
      const nativeLimit = quantity(amount.limit);
      const fraction = amount.unit === 'percent' || usedFraction !== null || remainingFraction !== null;
      const scale = amount.unit === 'percent' ? 100 : 1;
      const used = fraction ? usedFraction ?? (amount.unit === 'percent' && nativeUsed !== null ? nativeUsed / 100 : null) : nativeUsed;
      const remaining = fraction ? remainingFraction ??
        (amount.unit === 'percent' && nativeRemaining !== null ? nativeRemaining / 100 : null) : nativeRemaining;
      if (fraction && amount.unit !== 'percent') {
        if (nativeUsed !== null) note(`Native used: ${nativeUsed} ${amount.unit}`);
        if (nativeRemaining !== null) note(`Native remaining: ${nativeRemaining} ${amount.unit}`);
        if (nativeLimit !== null) note(`Native limit: ${nativeLimit} ${amount.unit}`);
      }
      const unit = fraction ? { kind: 'fraction' } : amount.unit === 'usd' ? { kind: 'currency', code: 'USD' } :
        ['tokens', 'requests', 'credits'].includes(amount.unit) ? { kind: amount.unit } : { kind: 'other', label: amount.unit };
      add(account, { id, label, unit, used, remaining, notes,
        limited: limit.status === 'exhausted' ? true : limit.status === 'ok' || limit.status === 'warning' ? false : null,
        limit: nativeLimit === null || (fraction && amount.unit !== 'percent') ? null : nativeLimit / scale,
        resets_at_ms: instant(limit.window?.resetsAt),
        duration_seconds: durationSeconds(limit) });
    }
    if (report.resetCredits) {
      const account = text(metadata.accountId) ?? (groups.size === 1 ? groups.keys().next().value! : null);
      add(account, bankedResetInventory(provider, report.resetCredits, text(metadata.orgId), report.notes));
    }
    if (!groups.size) groups.set(text(metadata.accountId), []);
    let rows = providers.get(provider);
    if (!rows) providers.set(provider, rows = []);
    for (const [account_id, windows] of groups) {
      let row = rows.find(row => row.account.account_id === account_id && (account_id !== null || row.account.local_id === local_id));
      if (!row) {
        row = { account: { provider_id: provider, provider_name: provider, account_id, local_id,
          account_label: text(metadata.email) ?? text(metadata.account) }, observed_at_ms: at, observation: {} };
        rows.push(row);
        measurements.set(row, { labelAt: at, windows: new Map() });
      }
      const current = measurements.get(row)!;
      if (at >= current.labelAt) {
        row.account.account_label = text(metadata.email) ?? text(metadata.account);
        current.labelAt = at;
      }
      for (const window of windows) {
        const previous = current.windows.get(window.id);
        if (!previous || previous.at <= at) current.windows.set(window.id, { at, value: window });
      }
      if (current.windows.size > 64) throw new Error('native usage window capacity exceeded');
    }
  }
  let count = 0;
  for (const rows of providers.values()) {
    count += rows.length;
    const unknown = rows.filter(row => row.account.account_id === null && row.account.account_label === null);
    unknown.forEach((row, index) => { row.account.account_label = unknown.length > 1 ? `Unknown account ${index + 1}` : 'Unknown account'; });
    for (const row of rows) {
      const current = measurements.get(row)!;
      if (!current.windows.size) {
        row.observed_at_ms = current.labelAt;
        row.observation = { state: 'unavailable', reason: 'Native account reported no allowance measurements' };
      } else {
        let oldest = Infinity;
        const windows: UsageWindow[] = [];
        for (const measurement of current.windows.values()) {
          oldest = Math.min(oldest, measurement.at);
          measurement.value.observed_at_ms = measurement.value.unit.kind === 'resets'
            ? 0
            : measurement.value.used !== null || measurement.value.remaining !== null || measurement.value.limit !== null
              ? measurement.at : 0;
          windows.push(measurement.value);
        }
        row.observed_at_ms = oldest;
        row.observation = { state: 'available', source_at_ms: oldest, windows };
      }
    }
  }
  if (count > 32) throw new Error('native usage account capacity exceeded');
  return providers;
}

/** The response window that Omp itself ingests as this native limit, if there is one. */
function equivalentResponse(limit: NativeLimit): string | undefined {
  const codex = /^openai-codex:(primary|secondary)$/.exec(limit.id);
  if (codex) return responseWindowKey(codex[1], durationSeconds(limit));
  const anthropic = /^anthropic:(5h|7d)$/.exec(limit.id);
  if (anthropic) return responseWindowKey(`unified:${anthropic[1]}`, null);
}

/** Response headers name no narrower scope, so they can only measure an account-wide limit. */
function accountWide(report: UsageReport, { scope }: NativeLimit): boolean {
  return scope.provider === report.provider && !scope.projectId && !scope.modelId && !scope.tier && !scope.sharedGroup &&
    (!scope.orgId || scope.orgId === text(report.metadata?.orgId));
}

/** Accounts whose credential has exactly one report with one account scope; anything else is ambiguous. */
function signedAccounts(reports: readonly UsageReport[], snapshots: ReadonlyMap<string, readonly AccountObservation[]>): SignedAccounts {
  const signed = new Map<string, Map<string, SignedAccount>>();
  const seen = new Set<string>();
  for (const report of reports) {
    const credential = credentialId(report.metadata?.credentialId);
    if (!credential) continue;
    const key = JSON.stringify([report.provider, credential]);
    if (seen.has(key)) {
      signed.get(report.provider)?.delete(credential);
      continue;
    }
    seen.add(key);
    const scopes = new Set(report.limits.map(limit => limitAccount(report, limit)));
    if (scopes.size !== 1) continue;
    const [account_id] = scopes;
    const account = snapshots.get(report.provider)?.find(row => row.account.account_id === account_id &&
      (account_id !== null || row.account.local_id === credential));
    if (account?.observation.state !== 'available') continue;
    const windows = new Map<string, string | null>();
    for (const limit of report.limits) {
      const response = equivalentResponse(limit);
      if (response) windows.set(response, windows.has(response) || !accountWide(report, limit) ? null : limitWindowId(report, limit));
    }
    let credentials = signed.get(report.provider);
    if (!credentials) signed.set(report.provider, credentials = new Map());
    credentials.set(credential, { account, windows });
  }
  return signed;
}

/** Supported native quota reads plus response-only fallback for older extension APIs. */
export interface OmpUsageCollector {
  /** Observe the native selected model, without blocking its callback on quota I/O. */
  observe(ctx: ExtensionContext): void;
  /**
   * Observe an existing root response and the native credential that signed it, when Omp
   * supplies one. Attribution also needs the request's own model in `ctx.model`.
   */
  response(headers: Record<string, string>, credential: unknown, ctx: ExtensionContext): void;
  /** Retire quota reads and publication. */
  close(): void;
}

/** Share native AuthStorage authentication, caching and cooldowns without inspecting keys. */
export function createOmpUsageCollector(native: NativeCallbacks, warn: () => void): OmpUsageCollector {
  const publisher = createUsageCollector(native, warn);
  let context: ExtensionContext | undefined;
  let selected: string | undefined;
  let started = false;
  let nativeQuota = false;
  let latest = new Map<string, AccountObservation[]>();
  let bindings: { provider: string; credential: string; account_id: string }[] = [];
  const currentProvider = (ctx: ExtensionContext): string | undefined => ctx.models?.current()?.provider ?? ctx.model?.provider;
  const select = (ctx: ExtensionContext): void => {
    const provider = currentProvider(ctx);
    const api = ctx.modelRegistry?.authStorage?.usage;
    const canonical = provider ? api?.providerFor?.(provider)?.id ?? provider : undefined;
    const sessions = ctx.modelRegistry?.authStorage?.sessions;
    let credential: string | null = null;
    if (provider && sessions && 'sticky' in sessions && typeof sessions.sticky === 'function') {
      const metadata = sessions.sticky(provider, ctx.sessionManager.getSessionId()) as { credentialId?: unknown } | undefined;
      credential = credentialId(metadata?.credentialId);
    }
    let account: AccountObservation['account'] | undefined;
    const rows = canonical ? latest.get(canonical) : undefined;
    if (rows && credential) for (const row of rows) {
      if (row.account.local_id !== credential) continue;
      if (account) { account = undefined; break; }
      account = row.account;
    }
    if (!account && canonical && credential) {
      let id: string | undefined;
      let ambiguous = false;
      for (const binding of bindings) {
        if (binding.provider !== canonical || binding.credential !== credential) continue;
        if (id !== undefined && id !== binding.account_id) { ambiguous = true; break; }
        id = binding.account_id;
      }
      if (id && !ambiguous) {
        account = latest.get(canonical)?.find(row => row.account.account_id === id)?.account;
      }
    }
    publisher.select(canonical, account ? { account_id: account.account_id, local_id: credential } : undefined);
  };
  const unavailable = (provider: string, reason: string): AccountObservation[] => [{
    account: { provider_id: provider, provider_name: provider, account_id: null, account_label: null },
    observed_at_ms: Date.now(), observation: { state: 'unavailable', reason },
  }];
  const poller = createUsagePoller(publisher.signal, async signal => {
    const api = context?.modelRegistry?.authStorage?.usage;
    if (!api?.reports) return false;
    const fetched = await api.reports({ signal });
    if (signal.aborted) return false;
    const snapshots = ompAllowances(fetched ?? []);
    const provider = context && currentProvider(context);
    const canonical = provider ? api.providerFor?.(provider)?.id ?? provider : undefined;
    if (canonical && !snapshots.has(canonical)) snapshots.set(canonical, unavailable(canonical, 'Native provider returned no allowance report'));
    bindings = [];
    for (const report of fetched ?? []) {
      const credential = credentialId(report.metadata?.credentialId);
      const account_id = text(report.metadata?.accountId);
      if (credential && account_id) bindings.push({ provider: report.provider, credential, account_id });
    }
    latest = snapshots;
    publisher.snapshot(snapshots, signedAccounts(fetched ?? [], snapshots));
    if (context?.modelRegistry.authStorage.usage === api) select(context);
    return true;
  }, () => {
    const providers = new Set(latest.keys());
    const provider = context && currentProvider(context);
    if (provider) providers.add(context!.modelRegistry.authStorage.usage.providerFor?.(provider)?.id ?? provider);
    bindings = [];
    latest = new Map([...providers].map(id => [id, unavailable(id, 'Native allowance query failed')]));
    publisher.snapshot(latest);
    if (context) select(context);
  });
  const observe = (ctx: ExtensionContext): void => {
    context = ctx;
    const provider = currentProvider(ctx);
    nativeQuota = typeof ctx.modelRegistry?.authStorage?.usage?.reports === 'function';
    select(ctx);
    if (nativeQuota && (!started || provider !== selected)) {
      started = true;
      poller.refresh();
    }
    selected = provider;
  };
  return { observe, response(headers, credential, ctx) {
    observe(ctx);
    const signer = credentialId(credential);
    const provider = ctx.model?.provider;
    publisher.response(headers, signer && provider ? {
      provider: ctx.modelRegistry?.authStorage?.usage?.providerFor?.(provider)?.id ?? provider, credential: signer,
    } : undefined);
    if (nativeQuota) poller.refresh();
  }, close: () => publisher.close() };
}
