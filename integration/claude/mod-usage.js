import { createUsageCollector } from '../shared/usage.ts';

const checkpointKey = { plugin: 'bkpr-native-usage', key: 'checkpoint' };
const provider = 'anthropic';
const helperTimeoutMs = 5_000;

/** Convert the in-process allowance readings without inventing account or limit status. */
export function usageWindows(rateLimits) {
  return rateLimits.map(({ kind, percentUsed, resetsAt }) => {
    const reset = Date.parse(resetsAt ?? '');
    const [label, duration] = kind === 'five_hour' ? ['Five hours', 5 * 3600]
      : kind === 'seven_day' ? ['Seven days', 7 * 86400]
      : kind === 'spend_limit' ? ['Spend limit', null]
      : [kind, null];
    return {
      id: kind, label, unit: { kind: 'fraction' }, used: percentUsed / 100,
      remaining: null, limit: null,
      resets_at_ms: Number.isFinite(reset) && reset >= 0 ? reset : null,
      duration_seconds: duration,
    };
  });
}

function stop(current) {
  if (!current) return;
  current.ended = true;
  current.close?.();
}

async function debug($) {
  await $.ui.log('Bkpr usage collection stopped', { to: 'debug' });
}

async function begin($, current, program) {
  const path = await $.env.get('BKPR_INTEGRATION_FILE');
  if (!path || current.ended) {
    stop(current);
    return;
  }
  const source = ['--harness', 'claude', '--capture-file', path];
  const context = await $.process.run([program, 'capture', 'usage-context', ...source], {
    timeoutMs: helperTimeoutMs,
  });
  if (context.exitCode !== 0 || context.isStdoutTruncated) throw new Error('usage context unavailable');
  const { launch_id: launch, profile } = JSON.parse(context.stdout);
  const account = {
    provider_id: provider, provider_name: 'Anthropic', account_id: null, account_label: null,
    local_id: profile ?? null,
  };
  if (current.ended) return;

  const held = await $.state.get(checkpointKey);
  if (current.ended) return;
  let checkpoint = held.value?.launch === launch ? held.value : { launch, sequence: 0 };
  const claim = await $.state.set(checkpointKey, checkpoint, { ifVersion: held.version });
  if (!claim.isSet || current.ended) {
    stop(current);
    return;
  }
  let version = claim.version;
  let lastFingerprint = checkpoint.fingerprint;
  let lastObservedAt = checkpoint.observedAt ?? 0;
  const initial = await $.session.usage();
  if (current.ended) return;

  let recovery;
  current.restore = () => {
    if (current.conversationChanged && !current.ended && !recovery) {
      current.conversationChanged = false;
      recovery = (async () => {
        const held = await $.state.get(checkpointKey);
        if (held.value !== undefined || current.ended) return;
        const restored = await $.state.set(checkpointKey, checkpoint, { ifVersion: held.version });
        if (restored.isSet) version = restored.version;
      })().finally(() => { recovery = undefined; });
    }
    return recovery;
  };

  const collector = createUsageCollector({
    environment: { BKPR_CAPTURE_LAUNCH_ID: launch },
    async usage(report, signal) {
      signal.throwIfAborted();
      if (current.conversationChanged || recovery) await current.restore();
      const row = report.accounts[0];
      const sequence = checkpoint.sequence + 1;
      if (!Number.isSafeInteger(sequence)) throw new Error('usage sequence exhausted');
      const nextCheckpoint = {
        launch, sequence, fingerprint: JSON.stringify(row.observation.windows ?? []),
        observedAt: row.observed_at_ms,
      };
      // Reload claims a new state version. The old instance can't keep
      // reserving sequences, even with a callback still in flight.
      const reserved = await $.state.set(checkpointKey, nextCheckpoint, { ifVersion: version });
      if (!reserved.isSet) throw new Error('usage mod replaced');
      checkpoint = nextCheckpoint;
      version = reserved.version;
      signal.throwIfAborted();
      const active = row.observation.state === 'available'
        ? [{ provider_id: provider, account_id: null, local_id: row.account.local_id }] : [];
      const result = await $.process.run([program, 'capture', 'usage', '--stdin', ...source], {
        stdin: JSON.stringify({ ...report, sequence, active }), timeoutMs: helperTimeoutMs,
      });
      if (result.exitCode !== 0) throw new Error('usage report not accepted');
      return { accepted: true };
    },
  }, () => {
    if (current.ended) return;
    stop(current);
    void debug($);
  });

  current.close = () => collector.close();
  current.observe = (rateLimits, observedAt) => {
    const windows = usageWindows(rateLimits);
    const fingerprint = JSON.stringify(windows);
    if (fingerprint === lastFingerprint && (lastObservedAt !== 0 || observedAt === 0)) return;
    lastFingerprint = fingerprint;
    lastObservedAt = observedAt;
    const observation = windows.length
      ? { state: 'available', source_at_ms: null, windows }
      : { state: 'unavailable', reason: 'Claude has no native allowance reading' };
    collector.snapshot(new Map([[provider, [{ account, observed_at_ms: observedAt, observation }]]]));
  };
  if (current.pending) {
    const { rateLimits, observedAt } = current.pending;
    current.pending = undefined;
    current.observe(rateLimits, observedAt);
  } else {
    current.observe(initial.rateLimits, 0);
  }
}

async function publishModels($, state, program) {
  try {
    while (state.pending) {
      const { session, epoch } = state.pending;
      state.pending = undefined;
      try {
        const path = await $.env.get('BKPR_INTEGRATION_FILE');
        if (!path || state.epoch !== epoch) continue;
        const args = ['--harness', 'claude', '--capture-file', path];
        const current = await $.process.run([program, 'capture', 'model-context', ...args], {
          timeoutMs: helperTimeoutMs,
        });
        if (current.exitCode !== 0 || current.isStdoutTruncated || state.epoch !== epoch || state.pending) continue;
        const root = JSON.parse(current.stdout);
        if (root?.id !== session || root.source !== 'claude_hook') continue;
        // A queued PostModelSwitch can be older than the current native picker.
        const id = await $.session.model();
        if (await $.session.id() !== session || state.epoch !== epoch || state.pending) continue;
        const model = typeof id === 'string' && id.trim() && id.length <= 256 && !/[\u0000-\u001f\u007f-\u009f]/u.test(id)
          ? { kind: 'selected', id } : null;
        const reply = await $.process.run([program, 'capture', 'event', '--stdin', ...args], {
          stdin: JSON.stringify({ kind: 'model', conversation: root, context_id: session, model }),
          timeoutMs: helperTimeoutMs,
        });
        if (reply.exitCode !== 0 && state.epoch === epoch) await $.ui.log('Bkpr model observation was not accepted', { to: 'debug' });
      } catch {
        // Observations are passive. Never replay a lost receipt or drop a newer observation.
      }
    }
  } finally { state.running = false; }
}

function queueModel($, event, state, program) {
  if (event.agent_id != null || typeof event.session_id !== 'string') return;
  state.pending = { session: event.session_id, epoch: state.epoch };
  if (!state.running) {
    state.running = true;
    void publishModels($, state, program);
  }
}

/** Observe native quota changes without taking over Claude's UI or waiting on Bkpr. */
export function registerUsage(on, program) {
  let session;
  const model = { epoch: 0, pending: undefined, running: false };
  on('classic.SessionStart', ($, e, next) => {
    queueModel($, e, model, program);
    return next(e);
  });
  on('classic.PostModelSwitch', ($, e, next) => {
    queueModel($, e, model, program);
    return next(e);
  });

  on('session.start', ($, e, next) => {
    stop(session);
    const current = { ended: false };
    session = current;
    void begin($, current, program).catch(() => {
      if (current.ended) return;
      stop(current);
      return debug($);
    });
    return next(e);
  });
  on('session.measure', ($, e, next) => {
    if (session && !session.ended && e.changed.includes('rateLimits')) {
      const observedAt = Date.now();
      if (session.observe) session.observe(e.rateLimits, observedAt);
      else session.pending = { rateLimits: e.rateLimits, observedAt };
    }
    return next(e);
  });
  on('command.run', { command: 'clear' }, async ($, e, next) => {
    const result = await next(e);
    // The conversation's host state has cleared. Restore the launch checkpoint
    // before a reload can replace this worker, even with no new measurement.
    await session?.restore?.();
    return result;
  });
  on('session.end', ($, e, next) => {
    model.epoch++;
    model.pending = undefined;
    // These are conversation replacements inside the same authenticated
    // launch. Claude doesn't raise another session.start on /clear.
    if (e.reason === 'clear' || e.reason === 'resume') {
      if (session) session.conversationChanged = true;
    } else {
      stop(session);
      session = undefined;
    }
    return next(e);
  });
}
