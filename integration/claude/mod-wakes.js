const maxLine = 16_384;
// Only a person's own input lifts Claude's Stop; a plugin's prompt never does.
const userInput = new Set(['composer', 'bridge', 'sdk']);

// Claude follows `$` only through functions declared at the top of a module.

// Ending the input lets the helper report a last receipt before it exits.
async function release($, state, helper) {
  helper.closing = true;
  if (state.current === helper) state.current = undefined;
  if (!helper.token || helper.offering) return;
  // Leave to claim more work can already be on its way, so don't queue behind it.
  if (helper.resuming) await $.process.close({ token: helper.token }).catch(() => {});
  else await $.process.end({ token: helper.token }).catch(() => {});
}

// A retired helper reports its own receipt but no longer speaks for the launch.
function block(state, helper) {
  if (state.current === helper) state.blocked = true;
}

async function submit($, state, helper, wake) {
  const session = await $.session.id();
  if (helper.closing) {
    return { state: 'failed', reason: 'Claude stopped before the wake was offered' };
  }
  if (session !== wake.session_id) {
    return { state: 'failed', reason: 'Claude changed conversations before the wake was offered' };
  }
  const result = await $.prompt.submit({ text: wake.text, wait: false });
  if (result?.drop === undefined) return { state: 'accepted' };
  block(state, helper);
  return { state: 'failed', reason: `Claude did not take the wake: ${result.drop}` };
}

async function tell($, helper, message) {
  try {
    await $.process.send({ token: helper.token, text: `${JSON.stringify(message)}\n` });
  } catch {
    // The helper would wait forever for this line. Bkpr keeps an unreported wake as unknown.
    await $.process.close({ token: helper.token }).catch(() => {});
  }
}

async function offer($, state, helper, wake) {
  helper.offering = true;
  let outcome;
  try {
    outcome = await submit($, state, helper, wake);
  } catch {
    block(state, helper);
    outcome = { state: 'unknown', reason: 'Claude did not confirm whether it took the wake' };
  }
  await tell($, helper, { receipt: { id: wake.id, outcome } });
}

// The helper recorded its receipt and claims nothing more until told to. A Stop
// that overtook the receipt is therefore seen here, before the next claim.
async function resume($, state, helper, id) {
  helper.offering = false;
  if (state.blocked || helper.closing) {
    await release($, state, helper);
    return;
  }
  helper.resuming = true;
  await tell($, helper, { next: id });
  helper.resuming = false;
}

async function serve($, state, helper) {
  const path = await $.env.get('BKPR_INTEGRATION_FILE');
  if (!path || helper.closing) return;
  const { token } = await $.process.open({
    argv: [state.program, 'capture', 'claude-wake', '--harness', 'claude', '--capture-file', path],
  });
  helper.token = token;
  if (helper.closing) await release($, state, helper);
  let buffer = '';
  for (;;) {
    const piece = await $.process.read({ token });
    if (piece.exit) return;
    if (piece.stream !== 'stdout') continue;
    buffer += piece.text ?? '';
    const lines = buffer.split('\n');
    buffer = lines.pop();
    if (buffer.length > maxLine) throw new Error('oversized wake helper line');
    for (const line of lines) {
      const message = JSON.parse(line);
      if (message.ready) helper.ready = true;
      else if (message.wake) void offer($, state, helper, message.wake);
      else if (message.settled) void resume($, state, helper, message.settled);
    }
  }
}

async function supervise($, state) {
  while (state.started && !state.blocked && !state.current) {
    const helper = { closing: false, offering: false, resuming: false, ready: false };
    state.current = helper;
    try {
      await serve($, state, helper);
    } catch {
      if (helper.token) await $.process.close({ token: helper.token }).catch(() => {});
    }
    if (state.current !== helper) return;
    state.current = undefined;
    // A subscribed helper that died gets one immediate successor. After that,
    // the next turn opens it, so a failing helper can't spin.
    if (!helper.ready || !state.mayReopen) {
      await $.ui.log('Bkpr wake helper stopped', { to: 'debug' });
      return;
    }
    state.mayReopen = false;
  }
}

/**
 * Hand Bkpr's authenticated, body-free wake pointers to Claude's prompt queue.
 *
 * One launch-owned helper holds the daemon subscription. Claude attributes the
 * prompt to this plugin and decides whether and when it enters a turn.
 */
export function registerWakes(on, program) {
  const state = {
    program, current: undefined, started: false, blocked: false, mayReopen: true, stops: 0,
  };

  on('session.start', ($, e, next) => {
    if (state.current) void release($, state, state.current);
    state.started = true;
    void supervise($, state).catch(() => {});
    return next(e);
  });
  on('session.stop', ($, e, next) => {
    // Claude now refuses plugin prompts until the user's next input. Dropping
    // the subscription leaves later work pending in Bkpr until then.
    state.blocked = true;
    state.stops += 1;
    if (state.current) void release($, state, state.current);
    return next(e);
  });
  on('prompt.submit', async ($, e, next) => {
    const { stops } = state;
    const result = await next(e);
    // Input that a Stop overtook doesn't count as input after that Stop.
    if (stops === state.stops && userInput.has(e.origin?.kind) && result?.drop === undefined) {
      state.blocked = false;
      state.mayReopen = true;
      void supervise($, state).catch(() => {});
    }
    return result;
  });
  on('turn.complete', ($, e, next) => {
    void supervise($, state).catch(() => {});
    return next(e);
  });
  on('session.end', ($, e, next) => {
    // The helper follows /clear, /resume and /branch through the conversation
    // that Claude's own hook binds; only a real end releases it.
    if (e.reason !== 'clear' && e.reason !== 'resume') {
      state.started = false;
      if (state.current) void release($, state, state.current);
    }
    return next(e);
  });
}
