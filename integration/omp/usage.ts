import type { ExtensionContext } from '@oh-my-pi/pi-coding-agent';
import type { UsageReport } from '@oh-my-pi/pi-ai/usage';
import type { NativeCallbacks } from '../shared/native.ts';
import { createUsageCollector, type AccountObservation, type UsageWindow } from '../shared/usage.ts';
import { createUsagePoller } from '../shared/usage-poll.ts';

const quantity = (value: unknown, signed = false): number | null =>
  typeof value === 'number' && Number.isFinite(value) && (signed || value >= 0) ? value : null;
const instant = (value: unknown): number | null =>
  typeof value === 'number' && Number.isSafeInteger(value) && value >= 0 ? value : null;
const text = (value: unknown): string | null =>
  typeof value === 'string' && value.length > 0 && value.length <= 256 && Buffer.byteLength(value) <= 256 && !/[\u0000-\u001f\u007f]/u.test(value) ? value : null;
const credentialId = (value: unknown): string | null =>
  typeof value === 'number' && Number.isSafeInteger(value) && value >= 0 ? String(value) : text(value);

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
      const account = text(limit.scope.accountId) ?? text(metadata.accountId);
      const org = limit.scope.orgId ?? text(metadata.orgId);
      const windowId = limit.window?.id ?? limit.scope.windowId;
      const id = org || limit.scope.projectId || limit.scope.modelId || limit.scope.tier || limit.scope.sharedGroup ||
        windowId || limit.scope.windowId || limit.scope.shared !== undefined || limit.scope.provider !== provider
        ? JSON.stringify([limit.id, limit.scope.provider, org, limit.scope.projectId, limit.scope.modelId, limit.scope.tier,
          limit.scope.sharedGroup, limit.scope.shared, windowId, limit.scope.windowId]) : limit.id;
      const label = limit.label;
      if (!text(id) || !text(label)) throw new Error('native usage label exceeds capture bounds');
      const notes: string[] = [];
      const note = (value: string): void => {
        if (notes.length >= 256 || !text(value)) throw new Error('native usage qualifiers exceed capture bounds');
        notes.push(value);
      };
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
      const seconds = limit.window?.durationMs === undefined ? null : limit.window.durationMs / 1000;
      add(account, { id, label, unit, used, remaining, notes,
        limited: limit.status === 'exhausted' ? true : limit.status === 'ok' || limit.status === 'warning' ? false : null,
        limit: nativeLimit === null || (fraction && amount.unit !== 'percent') ? null : nativeLimit / scale,
        resets_at_ms: instant(limit.window?.resetsAt),
        duration_seconds: seconds !== null && Number.isSafeInteger(seconds) && seconds > 0 ? seconds : null });
    }
    if (report.resetCredits) {
      const account = text(metadata.accountId) ?? (groups.size === 1 ? groups.keys().next().value! : null);
      const notes: string[] = [];
      if (report.resetCredits.eligible !== undefined) notes.push(`Eligible: ${report.resetCredits.eligible}`);
      if (report.resetCredits.reason) notes.push(report.resetCredits.reason);
      if (report.resetCredits.cooldownUntil) notes.push(`Cooldown until: ${report.resetCredits.cooldownUntil}`);
      const org = text(metadata.orgId);
      if (org) notes.push(`Organization: ${org}`);
      if (notes.some(value => !text(value))) throw new Error('native reset qualifiers exceed capture bounds');
      for (const [id, label, value] of [
        ['reset-credits:available', 'Banked resets', report.resetCredits.availableCount],
        ['reset-credits:redeemable', 'Redeemable resets', report.resetCredits.redeemableCount],
      ] as const) {
        if (quantity(value) !== null) add(account, { id: org ? JSON.stringify([id, org]) : id, label, notes, unit: { kind: 'other', label: 'resets' },
          used: null, remaining: value!, limit: null, resets_at_ms: null, duration_seconds: null });
      }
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

/** Supported native quota reads plus response-only fallback for older extension APIs. */
export interface OmpUsageCollector {
  /** Observe the native selected model, without blocking its callback on quota I/O. */
  observe(ctx: ExtensionContext): void;
  /** Observe an existing root response; let native AuthStorage own header/account attribution. */
  response(headers: Record<string, string>, ctx: ExtensionContext): void;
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
    let account = canonical && credential ? latest.get(canonical)?.find(row => row.account.local_id === credential)?.account : undefined;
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
    publisher.snapshot(snapshots);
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
  return { observe, response(headers, ctx) {
    observe(ctx);
    publisher.response(headers);
    if (nativeQuota) poller.refresh();
  }, close: () => publisher.close() };
}
