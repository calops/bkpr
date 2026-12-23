import { expect, test } from 'bun:test';
import { setImmediate as nextTurn } from 'node:timers/promises';
import { registerWakes } from './mod-wakes.js';

const settle = async () => { for (let i = 0; i < 6; i += 1) await nextTurn(); };

function fixture(submit = async ({ text }) => ({ text })) {
  const hooks = {};
  const children = [];
  const prompts = [];
  const host = {
    session: 'one',
    $: {
      env: { get: async () => '/fixture/capture.json' },
      ui: { log: async () => {} },
      session: { id: async () => host.session },
      prompt: { submit: (args) => { prompts.push(args); return submit(args); } },
      process: {
        open: async ({ argv }) => {
          const child = { argv, sent: [], resumed: [], ended: false, queue: [], waiting: [] };
          child.push = (piece) => {
            const waiter = child.waiting.shift();
            if (waiter) waiter(piece); else child.queue.push(piece);
          };
          child.line = (value) => child.push({ stream: 'stdout', text: `${JSON.stringify(value)}\n` });
          child.exit = () => child.push({ exit: { code: 1 } });
          children.push(child);
          return { token: child };
        },
        read: async ({ token }) => token.queue.shift()
          ?? new Promise((resolve) => token.waiting.push(resolve)),
        send: async ({ token, text }) => {
          const { receipt, next } = JSON.parse(text);
          if (next) token.resumed.push(next);
          else {
            token.sent.push(receipt);
            token.line({ settled: receipt.id });
          }
        },
        end: async ({ token }) => { token.ended = true; token.exit(); },
        close: async ({ token }) => { token.ended = true; token.closed = true; token.exit(); },
      },
    },
  };
  registerWakes((event, ...rest) => { hooks[event] = rest.at(-1); }, '/bkpr');
  return {
    host, children, prompts,
    start: (event, e, next) => hooks[event](host.$, e, next),
    raise: async (event, e = {}, result = {}) => {
      const answer = await hooks[event](host.$, e, async () => result);
      await settle();
      return answer;
    },
    wake: async (child, id, session = 'one') => {
      child.line({ wake: { id, session_id: session, text: `pointer ${id}` } });
      await settle();
    },
  };
}
const typed = { text: 'hello', origin: { kind: 'composer' } };

test('a wake enters the native queue as this plugin and reports its own receipt', async () => {
  const run = fixture();
  await run.raise('session.start');
  expect(run.children[0].argv).toEqual([
    '/bkpr', 'capture', 'claude-wake', '--harness', 'claude', '--capture-file', '/fixture/capture.json',
  ]);
  await run.wake(run.children[0], 'a');
  expect(run.prompts).toEqual([{ text: 'pointer a', wait: false }]);
  expect(run.children[0].sent).toEqual([{ id: 'a', outcome: { state: 'accepted' } }]);
  expect(run.children[0].resumed).toEqual(['a']);
  expect(run.children[0].ended).toBe(false);
});

test('Stop reports the dropped wake and holds later ones until the user types', async () => {
  let drop;
  const run = fixture(() => new Promise((resolve) => { drop = resolve; }));
  await run.raise('session.start');
  await run.wake(run.children[0], 'a');
  await run.raise('session.stop', { isTurnRunning: true, source: 'user' });
  expect(run.children[0].ended).toBe(false);
  drop({ drop: 'removed' });
  await settle();
  expect(run.children[0].sent[0]).toMatchObject({ outcome: { state: 'failed' } });
  expect(run.children[0].ended).toBe(true);
  await run.raise('turn.complete');
  await run.raise('prompt.submit', { origin: { kind: 'plugin', name: 'other' } });
  await run.raise('prompt.submit', typed, { drop: 'refused' });
  expect(run.children).toHaveLength(1);
  await run.raise('prompt.submit', typed);
  expect(run.children).toHaveLength(2);
  expect(run.prompts).toHaveLength(1);
});

for (const [late, state] of [['drop', 'failed'], ['error', 'unknown']]) {
  test(`a retired helper's late ${late} leaves its successor open`, async () => {
    const pending = [];
    const run = fixture(() => new Promise((resolve, reject) => pending.push({ resolve, reject })));
    await run.raise('session.start');
    await run.wake(run.children[0], 'a');
    await run.raise('session.stop');
    await run.raise('prompt.submit', typed);
    expect(run.children).toHaveLength(2);
    if (late === 'drop') pending[0].resolve({ drop: 'removed' });
    else pending[0].reject(new Error('lost'));
    await settle();
    expect(run.children[0].sent[0].outcome.state).toBe(state);
    expect(run.children[0].ended).toBe(true);
    await run.wake(run.children[1], 'b');
    pending[1].resolve({ text: 'pointer b' });
    await settle();
    expect(run.children[1].sent).toEqual([{ id: 'b', outcome: { state: 'accepted' } }]);
    expect(run.children[1].ended).toBe(false);
  });
}

test('Stop overtaking an accepted receipt keeps the helper from claiming more', async () => {
  const run = fixture();
  await run.raise('session.start');
  const { send } = run.host.$.process;
  let deliver;
  run.host.$.process.send = async (args) => {
    await new Promise((resolve) => { deliver = resolve; });
    return send(args);
  };
  await run.wake(run.children[0], 'a');
  await run.raise('session.stop');
  expect(run.children[0].ended).toBe(false);
  deliver();
  await settle();
  expect(run.children[0].sent).toEqual([{ id: 'a', outcome: { state: 'accepted' } }]);
  expect(run.children[0].resumed).toEqual([]);
  expect(run.children[0].ended).toBe(true);
  expect(run.children).toHaveLength(1);
  await run.raise('prompt.submit', typed);
  expect(run.children).toHaveLength(2);
});

test('Stop overtaking the leave to continue closes the helper at once', async () => {
  const run = fixture();
  await run.raise('session.start');
  const { send } = run.host.$.process;
  run.host.$.process.send = (args) => (
    JSON.parse(args.text).next ? new Promise(() => {}) : send(args)
  );
  await run.wake(run.children[0], 'a');
  expect(run.children[0].ended).toBe(false);
  await run.raise('session.stop');
  expect(run.children[0].closed).toBe(true);
  expect(run.children).toHaveLength(1);
});

test('an offer retired while checking the conversation never reaches Claude', async () => {
  const run = fixture();
  await run.raise('session.start');
  let answer;
  run.host.$.session.id = () => new Promise((resolve) => { answer = resolve; });
  await run.wake(run.children[0], 'a');
  await run.raise('session.stop');
  await run.raise('prompt.submit', typed);
  answer('one');
  await settle();
  expect(run.prompts).toEqual([]);
  expect(run.children[0].sent[0].outcome.state).toBe('failed');
  expect(run.children[0].ended).toBe(true);
  expect(run.children).toHaveLength(2);
  expect(run.children[1].ended).toBe(false);
});

test('input entered before Stop does not lift it when it settles later', async () => {
  const run = fixture();
  await run.raise('session.start');
  let finish;
  const input = run.start('prompt.submit', typed, () => new Promise((resolve) => { finish = resolve; }));
  await run.raise('session.stop');
  finish({});
  await input;
  await settle();
  expect(run.children).toHaveLength(1);
  expect(run.children[0].ended).toBe(true);
  await run.raise('prompt.submit', typed);
  expect(run.children).toHaveLength(2);
});

test('a helper that cannot receive its receipt is replaced without another offer', async () => {
  const run = fixture();
  await run.raise('session.start');
  run.children[0].line({ ready: 'one' });
  const { send } = run.host.$.process;
  run.host.$.process.send = async () => { throw new Error('closed pipe'); };
  await run.wake(run.children[0], 'a');
  run.host.$.process.send = send;
  expect(run.children[0].closed).toBe(true);
  expect(run.children).toHaveLength(2);
  expect(run.prompts).toHaveLength(1);
  await run.wake(run.children[1], 'b');
  expect(run.children[1].sent[0]).toMatchObject({ id: 'b', outcome: { state: 'accepted' } });
});

test('an uncertain submission is unknown, never offered again and waits for the user', async () => {
  const run = fixture(async () => { throw new Error('worker lost'); });
  await run.raise('session.start');
  await run.wake(run.children[0], 'a');
  expect(run.children[0].sent[0].outcome.state).toBe('unknown');
  await run.raise('turn.complete');
  expect(run.prompts).toHaveLength(1);
  expect(run.children).toHaveLength(1);
});

test('a wake for the previous conversation is refused and the helper stays', async () => {
  const run = fixture();
  await run.raise('session.start');
  await run.raise('session.end', { reason: 'clear' });
  run.host.session = 'two';
  await run.wake(run.children[0], 'old', 'one');
  expect(run.prompts).toEqual([]);
  expect(run.children[0].sent[0].outcome.state).toBe('failed');
  await run.wake(run.children[0], 'new', 'two');
  expect(run.prompts).toHaveLength(1);
  expect(run.children).toHaveLength(1);
});

test('a lost helper gets one immediate successor, then waits for a turn', async () => {
  const run = fixture();
  await run.raise('session.start');
  for (const child of [0, 1]) {
    run.children[child].line({ ready: 'one' });
    run.children[child].exit();
    await settle();
  }
  expect(run.children).toHaveLength(2);
  await run.raise('turn.complete');
  expect(run.children).toHaveLength(3);
  await run.raise('session.end', { reason: 'prompt_input_exit' });
  expect(run.children[2].ended).toBe(true);
  await run.raise('turn.complete');
  expect(run.children).toHaveLength(3);
});
