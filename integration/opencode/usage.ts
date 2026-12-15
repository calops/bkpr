import type { Plugin } from '@opencode/plugin/tui';
import type { UsageLimits } from '@opencode/schema/usage-limits';
import type { LocationRef } from '@opencode/client';
import type { NativeCallbacks } from '../shared/native.ts';
import { createUsageCollector, type AccountObservation, type UsageWindow } from '../shared/usage.ts';
import { createUsagePoller } from '../shared/usage-poll.ts';

const PROVIDERS = ['opencode', 'opencode-go'] as const;
const names = { opencode: 'OpenCode Console', 'opencode-go': 'OpenCode Go' };

/** Preserve each native Go meter and independently scoped Console spend cap. */
export function opencodeAllowances(info: UsageLimits.Info, observed_at_ms: number): Map<string, AccountObservation[]> {
  const accounts = new Map<string, AccountObservation[]>();
  const add = (provider: typeof PROVIDERS[number], windows: UsageWindow[]): void => {
    if (windows.length > 64 || new Set(windows.map(window => window.id)).size !== windows.length || windows.some(window =>
      [window.id, window.label].some(text => !text || text.length > 256 || Buffer.byteLength(text) > 256 || /[\u0000-\u001f\u007f]/u.test(text)) ||
      (window.notes?.length ?? 0) > 256 || window.notes?.some(text => !text || text.length > 256 ||
        Buffer.byteLength(text) > 256 || /[\u0000-\u001f\u007f]/u.test(text)))) {
      throw new Error('native usage windows exceed capture bounds');
    }
    accounts.set(provider, [{ account: { provider_id: provider, provider_name: names[provider],
      account_id: null, local_id: info.workspace.id, account_label: info.workspace.name || null }, observed_at_ms,
      observation: windows.length ? { state: 'available', source_at_ms: null, windows } :
        { state: 'unavailable', reason: 'Native workspace reported no allowance measurements' } }]);
  };
  if (info.go) {
    const windows: UsageWindow[] = [];
    for (const [id, meter] of Object.entries(info.go)) {
      windows.push({ id, label: id, unit: { kind: 'fraction' }, used: meter.percent / 100, limited: meter.limited,
        notes: ['Scope: OpenCode Go member allowance'], remaining: null, limit: null, resets_at_ms: meter.resetsAt, duration_seconds: null });
    }
    add('opencode-go', windows);
  } else add('opencode-go', []);
  const budgets: UsageWindow[] = [];
  for (const budget of info.budgets) {
    if (budgets.length >= 64) throw new Error('native usage window capacity exceeded');
    const label = `Budget ${budget.id}`;
    const scope = [`Members: ${budget.scope}`, `Aggregation: ${budget.per}`, `Coverage: ${budget.coverage}`,
      `Shared: ${budget.shared}`, `Picked individually: ${budget.picked}`];
    if (budget.inputPriceAtLeast !== undefined) scope.push(`Minimum input price (USD per million tokens): ${budget.inputPriceAtLeast}`);
    for (const vendor of budget.vendors) {
      if (scope.length >= 256) throw new Error('native usage qualifier capacity exceeded');
      scope.push(`Vendor: ${vendor}`);
    }
    const notes = scope.slice();
    for (const model of budget.models) {
      if (notes.length >= 256) throw new Error('native usage qualifier capacity exceeded');
      notes.push(`Model: ${model.providerID}/${model.modelID} (${model.name})`);
    }
    if (budget.per === 'model') {
      if (notes.length >= 256) throw new Error('native usage qualifier capacity exceeded');
      notes.push('Spend: highest single-model spend');
    }
    budgets.push({ id: JSON.stringify(['budget', budget.id]), label, notes, limited: null, unit: { kind: 'currency', code: 'USD' },
      used: budget.spent, remaining: null, limit: budget.limit, resets_at_ms: budget.resetsAt, duration_seconds: null });
    if (budget.per === 'model') {
      for (const model of budget.models) {
        if (budgets.length >= 64) throw new Error('native usage window capacity exceeded');
        budgets.push({ id: JSON.stringify(['budget', budget.id, 'model', model.providerID, model.modelID]),
          label: `${budget.id} · ${model.name}`, notes: [...scope, `Model: ${model.providerID}/${model.modelID} (${model.name})`],
          limited: null, unit: { kind: 'currency', code: 'USD' }, used: model.spent ?? null, remaining: null,
          limit: budget.limit, resets_at_ms: budget.resetsAt, duration_seconds: null });
      }
    }
  }
  add('opencode', budgets);
  return accounts;
}

/** Native TUI selection and location-scoped quota lifecycle. */
export interface OpenCodeUsageCollector {
  /** Observe native model/location selection without awaiting quota reads. */
  observe(): void;
  /** Cancel quota reads and callbacks on native deactivation. */
  close(): void;
}

/** Use the supported native TUI client; no URL guessing, credentials or model calls. */
export function createOpenCodeUsageCollector(native: Pick<NativeCallbacks, 'environment' | 'usage'>, ctx: Plugin.Context, warn: () => void): OpenCodeUsageCollector {
  const publisher = createUsageCollector(native, warn, !ctx.client.experimental?.usage?.limits
    ? { minimum_version: '2.2.7', actual_version: ctx.app.version }
    : undefined);
  let location: LocationRef | undefined;
  let locationKey: string | undefined;
  let generation = 0;
  let queried = 0;
  let workspace: string | undefined;
  const select = (): void => {
    const provider = ctx.ui.model?.current()?.providerID;
    publisher.select(provider, workspace && (provider === 'opencode' || provider === 'opencode-go')
      ? { account_id: null, local_id: workspace } : undefined);
  };
  const unavailable = (reason: string): void => {
    workspace = undefined;
    select();
    publisher.snapshot(new Map(PROVIDERS.map(provider => [provider, [{
      account: { provider_id: provider, provider_name: names[provider], account_id: null, account_label: null },
      observed_at_ms: Date.now(), observation: { state: 'unavailable', reason },
    }]])));
  };
  const poller = createUsagePoller(publisher.signal, async signal => {
    if (!location) return false;
    const current = generation;
    const requested = location;
    queried = current;
    if (!ctx.client.experimental?.usage?.limits) {
      unavailable('Native OpenCode client does not expose usage limits');
      return false;
    }
    const response = await ctx.client.experimental.usage.limits({ location: requested }, { signal });
    if (signal.aborted || current !== generation) return false;
    if (response.location.directory !== requested.directory) throw new Error('native quota location mismatch');
    if (!response.data) unavailable('Native location is not signed in to OpenCode Console');
    else {
      const accounts = opencodeAllowances(response.data, Date.now());
      workspace = response.data.workspace.id;
      publisher.snapshot(accounts);
      select();
    }
    return true;
  }, () => { if (queried === generation) unavailable('Native OpenCode allowance query failed'); });
  return {
    observe() {
      const route = ctx.ui.router.current();
      const next = route.type === 'session' ? ctx.data.session.get(route.sessionID)?.location : ctx.location ?? ctx.data.location.default();
      const key = JSON.stringify(next);
      if (key !== locationKey || generation === 0) {
        locationKey = key;
        location = next;
        generation++;
        unavailable(next ? 'Reading native OpenCode allowances' : 'Native quota location is not ready');
        poller.refresh();
      }
      select();
    },
    close: () => publisher.close(),
  };
}
