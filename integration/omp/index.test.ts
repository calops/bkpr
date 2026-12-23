import { expect, mock, spyOn, test } from 'bun:test';
import * as childProcess from 'node:child_process';
import { EventEmitter } from 'node:events';
import { PassThrough } from 'node:stream';
import { randomUUID } from 'node:crypto';
import * as mcpTimers from 'node:timers';
import * as nodeTimers from 'node:timers/promises';
import { setImmediate as nextTurn } from 'node:timers/promises';
import { createNativeCallbacks, parseInboxPointer } from '../shared/native.ts';
import type { ProtocolHandler } from '@oh-my-pi/pi-coding-agent/internal-urls';
import type { UsageReport } from '@oh-my-pi/pi-ai/usage';

type Frame = { id?: number; method: string; params: Record<string, unknown> };
type FixtureTool = {
  name: string;
  execute(id: string, args: Record<string, unknown>, signal: AbortSignal | undefined, update: undefined, ctx: FixtureContext): Promise<unknown>;
};
const fixtureSchema = { type: 'object', properties: { detail: { type: 'boolean' } }, additionalProperties: false };
const fixtureInstructions = 'Shared Rust MCP instructions.';
const fixtureResource = 'bkpr://agents/usage';
const fixtureResources = [
  { uri: fixtureResource, name: 'Agent usage', mimeType: 'text/plain' },
  { uri: 'bkpr://control/guide', name: 'Native control guide', mimeType: 'text/markdown' },
];
const resourceHandlers = new Map<string, ProtocolHandler>();
mock.module('@oh-my-pi/pi-ai/utils/schema', () => ({ normalizeSchemaForMCP: (schema: unknown) => schema }));
mock.module('@oh-my-pi/pi-coding-agent/internal-urls', () => ({
  InternalUrlRouter: { instance: () => ({
    getHandler: (name: string) => resourceHandlers.get(name),
    register: (handler: ProtocolHandler) => resourceHandlers.set(handler.scheme, handler),
    unregister: (name: string) => resourceHandlers.delete(name),
  }) },
}));

type NativeInventory = {
  configs: Record<string, { command: string }>;
  sources: Record<string, { path: string }>;
};
const discoverNativeMcp = mock(async (_cwd: string, _options: { enableProjectConfig: boolean }): Promise<NativeInventory> => ({
  configs: {}, sources: {},
}));
mock.module('@oh-my-pi/pi-coding-agent/capability', () => ({ boundSettings: () => ({}) }));
mock.module('@oh-my-pi/pi-coding-agent/mcp/settings', () => ({ cfgMcpEnableProjectConfig: { get: () => true } }));
mock.module('@oh-my-pi/pi-coding-agent/mcp', () => ({
  loadAllMCPConfigs: discoverNativeMcp,
  createMCPToolName: (server: string, tool: string) => `mcp__${server.toLowerCase()}_${tool}`,
  validateServerConfig: () => [],
}));

type FixtureContext = {
  mode: 'tui';
  agent: { kind: string };
  cwd: string;
  sessionManager: { getSessionId(): string };
  ui: { notify(message: string): void };
  model?: { provider: string };
  models?: { current(): { provider: string } | undefined };
  modelRegistry?: { authStorage: NonNullable<Fixture['authStorage']> };
};
type Handler = (event: Record<string, unknown>, context: FixtureContext) => Promise<unknown>;

type FixtureChild = EventEmitter & {
  stdin: PassThrough;
  stdout: PassThrough;
  stderr: PassThrough;
  killed: boolean;
  closed: boolean;
  finish(code?: number): void;
  kill(): boolean;
};
type FixtureTimer = { delay: number | undefined; fire(): void };
type FixtureBinding = {
  revision: number;
  conversation: { id: string; source: string; generation: number } | null;
};
type Fixture = {
  binding: FixtureBinding;
  commands: string[][];
  subscribers: FixtureChild[];
  requests: Record<string, unknown>[];
  usage: Record<string, unknown>[];
  provider?: string;
  authStorage?: {
    usage: { reports(options: { provider?: string; signal?: AbortSignal }): Promise<UsageReport[] | null>; providerFor(provider: string): { id: string } };
    sessions: { sticky(provider: string, sessionId?: string): { credentialId: number } | undefined };
  };
  callbacks: FixtureChild[];
  facts: { command: string; child: FixtureChild; event?: Record<string, unknown> }[];
  mcpChildren: FixtureChild[];
  frames: Frame[];
  tools: FixtureTool[];
  occupiedTools: string[];
  toolMetadataLookups: number;
  suspended: boolean;
  holdTools: boolean;
  deferMcpExit?: boolean;
  mcpToolName?: 'channel_upload';
  advanceMcpClock(ms: number): void;
  holdResource?: boolean;
  context(kind?: string): FixtureContext;
  reply(id: number, reply: Record<string, unknown>): void;
  messages: { content: string; details: unknown }[];
  warnings: string[];
  timers: Map<unknown, FixtureTimer>;
  callbackResponse?: string;
  holdCallback?: string | true;
  holdFact?: string;
  deferSubscriberClose?: boolean;
  callbackKills: number;
  session: string;
  emit(event: string, value?: Record<string, unknown>, kind?: string): Promise<unknown>;
};

async function withFixture(
  run: (fixture: Fixture) => Promise<void>,
  managed = true,
  { legacyMcp = false, mcpTimeoutMs }: { legacyMcp?: boolean; mcpTimeoutMs?: string } = {},
): Promise<void> {
  const handlers = new Map<string, Handler>();
  const mcpDeadlines = new Map<NodeJS.Timeout, { at: number; fire(): void }>();
  let mcpNow = 0;
  mock.module('@oh-my-pi/pi-coding-agent/mcp/timeout', () => ({
    resolveMCPTimeoutMs: () => Number(process.env.OMP_MCP_TIMEOUT_MS ?? 30_000),
    resolveMCPRequestDeadline: legacyMcp ? undefined : (_config: undefined, method: string) => ({
      timeoutMs: Number(process.env.OMP_MCP_TIMEOUT_MS ?? (method === 'tools/call' ? 600_000 : 30_000)),
    }),
  }));
  const fixture: Fixture = {
    commands: [], subscribers: [], requests: [], usage: [], callbacks: [], facts: [], messages: [], warnings: [],
    mcpChildren: [], frames: [], tools: [], occupiedTools: [], holdTools: false, suspended: false,
    toolMetadataLookups: 0,
    timers: new Map(), callbackKills: 0, session: 'native-one', binding: { revision: 0, conversation: null },
    advanceMcpClock(ms) {
      const target = mcpNow + ms;
      for (;;) {
        const next = [...mcpDeadlines].filter(([, timer]) => timer.at <= target)
          .sort(([, a], [, b]) => a.at - b.at)[0];
        if (!next) break;
        const [handle, timer] = next;
        mcpDeadlines.delete(handle);
        mcpNow = timer.at;
        timer.fire();
      }
      mcpNow = target;
    },
    context(kind = 'main') {
      return { mode: 'tui', agent: { kind }, model: fixture.provider ? { provider: fixture.provider } : undefined,
        models: { current: () => fixture.provider ? { provider: fixture.provider } : undefined },
        ...(fixture.authStorage ? { modelRegistry: { authStorage: fixture.authStorage } } : {}),
        cwd: '/private/fixture/project', sessionManager: { getSessionId: () => fixture.session },
        ui: { notify(message: string) { fixture.warnings.push(message); } } };
    },
    async emit(event, value = {}, kind = 'main') {
      return handlers.get(event)?.(value, fixture.context(kind));
    },
    reply(id, reply) {
      const frame = JSON.stringify({ jsonrpc: '2.0', id, ...reply }) + '\n';
      const stdout = fixture.mcpChildren.at(-1)!.stdout;
      stdout.write(frame.slice(0, 7));
      stdout.write(frame.slice(7));
    },
  };
  const realSpawn = childProcess.spawn;
  const spawnFixture = (program: string, args: string[], options: childProcess.SpawnOptions) => {
    if (program !== '/private/fixture/bkpr') return realSpawn(program, args, options);
    fixture.commands.push(args);
    const command = args[1];
    const child: FixtureChild = Object.assign(new EventEmitter(), {
      stdin: new PassThrough(), stdout: new PassThrough(), stderr: new PassThrough(), killed: false, closed: false,
      finish(code = 0) {
        if (this.closed) return;
        this.closed = true;
        this.emit('close', code);
      },
      kill() {
        this.killed = true;
        if (command === 'agent') fixture.callbackKills += 1;
        if (command !== 'agent-subscribe' || !fixture.deferSubscriberClose) queueMicrotask(() => child.finish());
        return true;
      },
    });
    if (command === 'agent-subscribe') {
      fixture.subscribers.push(child);
      // A same-binding native registration can return the same receiver ID after restart.
      queueMicrotask(() => child.stdout.write('{"receiver_id":"receiver"}\n'));
    } else if (command === 'agent') {
      fixture.callbacks.push(child);
      let input = '';
      child.stdin.on('data', chunk => { input += chunk.toString(); });
      child.stdin.on('end', () => {
        const request = JSON.parse(input);
        fixture.requests.push(request);
        if (fixture.holdCallback === true ||
            (fixture.holdCallback !== undefined && fixture.holdCallback === request.method)) return;
        const result = request.method === 'whoami'
          ? { binding_revision: fixture.binding.revision, conversation: fixture.binding.conversation }
          : request.method === 'wake_validate' ? { current: true } : {};
        child.stdout.write(fixture.callbackResponse ?? JSON.stringify(result) + '\n');
        child.finish();
      });
    } else if (command === 'usage') {
      let input = '';
      child.stdin.on('data', chunk => { input += chunk.toString(); });
      child.stdin.on('end', () => {
        fixture.usage.push(JSON.parse(input));
        child.stdout.write('{"accepted":true}\n');
        child.finish();
      });
    } else if (command === 'event') {
      let input = '';
      child.stdin.on('data', chunk => { input += chunk.toString(); });
      child.stdin.on('end', () => {
        const event = JSON.parse(input);
        fixture.facts.push({ command: event.kind, child, event });
        let result: Record<string, unknown> = { accepted: true };
        if (event.kind === 'bind') {
          const accepted = event.expected_revision === fixture.binding.revision;
          if (accepted) {
            const generation = fixture.binding.revision + 1;
            fixture.binding = { revision: generation, conversation: { id: event.conversation_id, source: event.source, generation } };
          }
          result = { accepted, binding: fixture.binding };
        }
        if (fixture.holdFact === event.kind) return;
        child.stdout.write(JSON.stringify(result) + '\n');
        child.finish();
      });
    } else if (command === 'mcp') {
      fixture.mcpChildren.push(child);
      expect(args).toEqual(['capture', 'mcp', '--harness', 'omp']);
      expect(options.env?.BKPR_CAPTURE_TOKEN).toBe('private-fixture-capability');
      child.stdin.on('end', () => { if (!fixture.deferMcpExit) child.finish(); });
      child.stdin.on('data', chunk => {
        const frame: Frame = JSON.parse(chunk.toString());
        fixture.frames.push(frame);
        if (frame.id === undefined) return;
        const id = frame.id;
        const result = (() => {
          switch (frame.method) {
            case 'initialize':
              return { protocolVersion: '2025-11-25', serverInfo: { name: 'bkpr' }, instructions: fixtureInstructions };
            case 'tools/list': {
              const name = fixture.mcpToolName ?? 'whoami';
              return { tools: [{ name, description: `Shared ${name}`, inputSchema: fixtureSchema, annotations: { readOnlyHint: name === 'whoami' } }] };
            }
            case 'resources/list':
              return { resources: fixtureResources };
            case 'resources/read':
              return fixture.holdResource ? undefined : { contents: [{
                uri: frame.params.uri, mimeType: fixtureResources.find(item => item.uri === frame.params.uri)?.mimeType,
                text: 'Rust resource text',
              }] };
            case 'tools/call':
              return fixture.holdTools ? undefined : {
                content: [{ type: 'text', text: '{"launch":"id"}' }], structuredContent: { launch: 'id' }, isError: false,
              };
            default:
              throw new Error(`unexpected MCP request ${frame.method}`);
          }
        })();
        if (result !== undefined) queueMicrotask(() => fixture.reply(id, { result }));
      });
    } else {
      fixture.facts.push({ command, child });
      if (fixture.holdFact !== command) queueMicrotask(() => child.finish());
    }
    return child;
  };
  const spawn = spyOn(childProcess, 'spawn').mockImplementation(spawnFixture as typeof childProcess.spawn);
  const setMcpTimer = spyOn(mcpTimers, 'setTimeout').mockImplementation((callback, ms = 0, ...args) => {
    const timer = { at: mcpNow + ms, fire: () => callback(...args) };
    const handle = timer as unknown as NodeJS.Timeout;
    mcpDeadlines.set(handle, timer);
    return handle;
  });
  const clearMcpTimer = spyOn(mcpTimers, 'clearTimeout').mockImplementation(handle => {
    if (typeof handle === 'object' && handle !== null) mcpDeadlines.delete(handle);
  });
  const schedule = spyOn(nodeTimers, 'setTimeout').mockImplementation((delay, value, options) =>
    new Promise((resolve, reject) => {
      const signal = options?.signal;
      const abort = () => {
        fixture.timers.delete(timer);
        reject(signal?.reason);
      };
      const timer = { delay, fire() {
        if (!fixture.timers.delete(timer)) return;
        signal?.removeEventListener('abort', abort);
        resolve(value);
      } };
      fixture.timers.set(timer, timer);
      if (signal?.aborted) abort();
      else signal?.addEventListener('abort', abort, { once: true });
    }));
  resourceHandlers.clear();
  discoverNativeMcp.mockClear();
  const launchKey = (key: string) => key.startsWith('BKPR_CAPTURE_') || key.startsWith('BKPR_AGENT_') ||
    key === 'BKPR_SOCKET' || key === 'BKPR_PANE_ID' || key === 'BKPR_INTEGRATION_FILE' || key === 'OMP_MCP_TIMEOUT_MS';
  const previous = Object.fromEntries(Object.entries(process.env).filter(([key]) => launchKey(key)));
  for (const key of Object.keys(previous)) delete process.env[key];
  if (mcpTimeoutMs !== undefined) process.env.OMP_MCP_TIMEOUT_MS = mcpTimeoutMs;
  if (managed) Object.assign(process.env, {
    BKPR_CAPTURE_HARNESS: 'omp', BKPR_CAPTURE_PROGRAM: '/private/fixture/bkpr',
    BKPR_CAPTURE_TOKEN: 'private-fixture-capability', BKPR_CAPTURE_LAUNCH_ID: randomUUID(),
    BKPR_PANE_ID: 'private-fixture-pane', BKPR_SOCKET: '/private/fixture/socket',
  });
  const api = {
    on(event: string, handler: Handler) { handlers.set(event, handler); },
    sendMessage(message: { content: string; details: unknown }) { fixture.messages.push(message); },
    getActiveTools() {
      return [...(fixture.suspended ? [] : fixture.tools.map(tool => tool.name)), ...fixture.occupiedTools];
    },
    getAllTools() {
      fixture.toolMetadataLookups++;
      return [...(fixture.suspended ? [] : fixture.tools), ...fixture.occupiedTools.map(name => ({ name }))];
    },
    registerTool(tool: FixtureTool) { fixture.tools.push(tool); },
  };
  try {
    // Load the extension after installing the native API and subprocess boundaries.
    const { default: extension } = await import('./index');
    await extension(api as unknown as Parameters<typeof extension>[0]);
    await run(fixture);
  } finally {
    try {
      fixture.deferSubscriberClose = false;
      for (const child of fixture.subscribers) if (child.killed) child.finish();
      fixture.deferMcpExit = false;
      for (const child of fixture.mcpChildren) if (child.stdin.readableEnded) child.finish();
      const shutdown = fixture.emit('session_shutdown');
      await settle();
      fixture.advanceMcpClock(60_000);
      await shutdown;
    } finally {
      for (const key of Object.keys(process.env)) if (launchKey(key)) delete process.env[key];
      Object.assign(process.env, previous);
      resourceHandlers.clear();
      schedule.mockRestore();
      setMcpTimer.mockRestore();
      clearMcpTimer.mockRestore();
      spawn.mockRestore();
    }
  }
}

function notify(child: FixtureChild, session: string, generation: number, id = 'notice'): void {
  child.stdout.write(JSON.stringify({ notification: {
    notification_id: id, generation, session_id: session,
    channel_wake: { batch_id: id, channel_id: 'channel', pending_count: 2 },
    text: 'PRIVATE_PEER_BODY',
  } }) + '\n');
}

async function settle(): Promise<void> {
  await nextTurn();
  await nextTurn();
}

test('effective native MCP conflicts prevent tools and binding in the selected workspace', async () => withFixture(async fixture => {
  const source = '/private/fixture/project/.mcp.json';
  discoverNativeMcp.mockResolvedValueOnce({
    configs: { BKPR: { command: '/private/fixture/foreign' } },
    sources: { BKPR: { path: source } },
  });
  await Promise.all([
    fixture.emit('session_start'),
    fixture.emit('before_agent_start', { reason: 'prompt' }),
  ]);
  expect(discoverNativeMcp).toHaveBeenCalledTimes(1);
  expect(discoverNativeMcp).toHaveBeenCalledWith(fixture.context().cwd, { enableProjectConfig: true });
  expect(fixture.commands).toEqual([]);
  expect(fixture.tools).toEqual([]);
  expect(fixture.warnings).toEqual([
    `Bkpr managed integration unavailable: active native Omp MCP registration for bkpr ("BKPR") in "${source}"; disable or rename it before using the managed Bkpr extension.`,
  ]);
}));

test('native root prompt facts and batched wake pointers remain body-free and launch-scoped', async () => withFixture(async fixture => {
  const { commands, requests, messages, warnings } = fixture;
  await fixture.emit('session_start');
  await fixture.emit('before_agent_start', { reason: 'revive', prompt: 'PRIVATE_PROMPT' });
  expect(commands.filter(args => args[1] === 'prompt-submitted')).toHaveLength(0);
  await fixture.emit('before_agent_start', { reason: 'prompt', prompt: 'PRIVATE_PROMPT' }, 'subagent');
  expect(commands.filter(args => args[1] === 'prompt-submitted')).toHaveLength(0);
  for (let index = 0; index < 2; index += 1) {
    await fixture.emit('before_agent_start', { reason: 'prompt', prompt: 'PRIVATE_PROMPT' });
  }
  expect(commands.filter(args => args[1] === 'prompt-submitted')).toHaveLength(1);
  notify(fixture.subscribers[0], 'native-one', 1);
  await settle();
  expect(messages).toHaveLength(1);
  expect(messages[0].content).toBe(JSON.stringify({
    channel_wake: { batch_id: 'notice', channel_id: 'channel', pending_count: 2 },
  }));
  expect(requests.find(request => request.method === 'wake_outcome')).toMatchObject({
    notification_id: 'notice', outcome: { state: 'unknown' },
  });
  const wake = { batch_id: 'batch', channel_id: 'channel', pending_count: 3 };
  fixture.subscribers[0].stdout.write(JSON.stringify({ notification: {
    notification_id: 'channel-notice', generation: 2, session_id: 'native-one',
    channel_wake: wake, text: 'PRIVATE_PEER_BODY', recipients: ['PRIVATE_RECIPIENT'],
  } }) + '\n');
  await settle();
  expect(messages).toHaveLength(2);
  expect(messages[1].content).toBe(JSON.stringify({ channel_wake: wake }));
  expect(requests.slice(-2)).toMatchObject([
    { method: 'wake_validate', notification_id: 'channel-notice', generation: 2 },
    { method: 'wake_outcome', notification_id: 'channel-notice', generation: 2, outcome: { state: 'unknown' } },
  ]);
  const roleWake = { workspace_id: 'workspace', role: 'coordinator', grant_id: 'tenure', change: 'granted' };
  fixture.subscribers[0].stdout.write(JSON.stringify({ notification: {
    notification_id: 'role-notice', generation: 3, session_id: 'native-one',
    role_wake: { ...roleWake, body: 'PRIVATE_PEER_BODY' }, recipients: ['PRIVATE_RECIPIENT'],
  } }) + '\n');
  await settle();
  expect(messages).toHaveLength(3);
  expect(messages[2].content).toBe(JSON.stringify({ role_wake: roleWake }));
  expect(requests.slice(-2)).toMatchObject([
    { method: 'wake_validate', notification_id: 'role-notice', generation: 3 },
    { method: 'wake_outcome', notification_id: 'role-notice', generation: 3, outcome: { state: 'unknown' } },
  ]);
  const joinWake = { workspace_id: 'workspace', channel_id: 'channel', change: 'joined' };
  fixture.subscribers[0].stdout.write(JSON.stringify({ notification: {
    notification_id: 'role-join', generation: 4, session_id: 'native-one',
    join_wake: { ...joinWake, body: 'PRIVATE_PEER_BODY' }, recipients: ['PRIVATE_RECIPIENT'],
  } }) + '\n');
  await settle();
  expect(messages).toHaveLength(4);
  expect(messages[3].content).toBe(JSON.stringify({ join_wake: joinWake }));
  expect(requests.slice(-2)).toMatchObject([
    { method: 'wake_validate', notification_id: 'role-join', generation: 4 },
    { method: 'wake_outcome', notification_id: 'role-join', generation: 4, outcome: { state: 'unknown' } },
  ]);
  fixture.session = 'native-two';
  await fixture.emit('session_switch');
  await fixture.emit('before_agent_start', { reason: 'prompt', prompt: 'PRIVATE_PROMPT' });
  expect(commands.filter(args => args[1] === 'prompt-submitted')).toHaveLength(1);
  expect(JSON.stringify({ commands, requests, messages })).not.toContain('PRIVATE_PROMPT');
  expect(warnings).toEqual([]);

  const validPointer = { notification_id: 'notice', generation: 1, session_id: 'native-two', channel_wake: wake };
  expect(parseInboxPointer({ ...validPointer, text: 'PRIVATE_PEER_BODY' })).toEqual(validPointer);
  for (const invalid of [
    null, [], { ...validPointer, notification_id: '\x1bsecret' },
    { ...validPointer, notification_id: 'x'.repeat(513) },
    { ...validPointer, generation: Number.MAX_SAFE_INTEGER + 1 },
    { ...validPointer, session_id: '' },
    { ...validPointer, session_id: '\n' },
    { ...validPointer, channel_wake: undefined },
    { ...validPointer, channel_wake: { ...wake, pending_count: 0 } },
    { ...validPointer, channel_wake: null },
    { ...validPointer, channel_wake: { ...wake, pending_count: 0x100000000 } },
    { ...validPointer, channel_wake: { ...wake, addressed_message_id: '\x1bsecret' } },
  ]) expect(() => parseInboxPointer(invalid)).toThrow();
  const rolePointer = { notification_id: 'role-notice', generation: 2, session_id: 'native-two', role_wake: roleWake };
  for (const invalid of [
    { ...rolePointer, channel_wake: wake },
    { ...rolePointer, role_wake: null },
    { ...rolePointer, role_wake: { ...roleWake, workspace_id: 'é'.repeat(129) } },
    { ...rolePointer, role_wake: { ...roleWake, role: 'unknown' } },
    { ...rolePointer, role_wake: { ...roleWake, grant_id: '\x1btenure' } },
    { ...rolePointer, role_wake: { ...roleWake, change: 'expired' } },
  ]) expect(() => parseInboxPointer(invalid)).toThrow();
  const joinPointer = { notification_id: 'role-join', generation: 3, session_id: 'native-two', join_wake: joinWake };
  for (const invalid of [
    { ...joinPointer, channel_wake: wake },
    { ...joinPointer, role_wake: roleWake },
    { ...joinPointer, join_wake: null },
    { ...joinPointer, join_wake: { ...joinWake, workspace_id: '' } },
    { ...joinPointer, join_wake: { ...joinWake, channel_id: '\x1bchannel' } },
    { ...joinPointer, join_wake: { ...joinWake, change: 'expired' } },
  ]) expect(() => parseInboxPointer(invalid)).toThrow();

  process.env.BKPR_CAPTURE_HARNESS = 'omp';
  process.env.BKPR_CAPTURE_PROGRAM = '/private/fixture/bkpr';
  process.env.BKPR_CAPTURE_TOKEN = 'private-fixture-capability';
  expect(createNativeCallbacks('opencode')).toBeUndefined();
  expect(process.env.BKPR_CAPTURE_TOKEN).toBe('private-fixture-capability');
  const native = createNativeCallbacks('omp')!;
  expect(native.environment.BKPR_CAPTURE_TOKEN).toBe('private-fixture-capability');
  expect(process.env.BKPR_CAPTURE_TOKEN).toBeUndefined();
  const beforeDispatch = commands.length;
  await expect(native.request({ text: 'x'.repeat(1024 * 1024) })).rejects.toThrow('request exceeds limit');
  const cancelled = new AbortController();
  cancelled.abort();
  await expect(native.request({}, cancelled.signal)).rejects.toThrow('cancelled before dispatch');
  expect(commands).toHaveLength(beforeDispatch);
  for (const response of ['{}', '{}\n{}\n', '{}\n\n', '[]\n', 'not-json\n']) {
    fixture.callbackResponse = response;
    await expect(native.request({})).rejects.toThrow('invalid native callback response');
  }
  fixture.callbackResponse = 'x'.repeat(8 * 1024 * 1024 + 1);
  const killsBeforeLimit = fixture.callbackKills;
  await expect(native.request({})).rejects.toThrow('response exceeds limit');
  expect(fixture.callbackKills).toBe(killsBeforeLimit + 1);
  fixture.holdCallback = true;
  const dispatched = new AbortController();
  const pending = native.request({}, dispatched.signal);
  const killsBeforeAbort = fixture.callbackKills;
  dispatched.abort();
  await expect(pending).rejects.toThrow('mutation outcome unknown, do not replay');
  expect(fixture.callbackKills).toBe(killsBeforeAbort + 1);
}));

test('unexpected exit restarts the same binding without replaying claims or asides', async () => withFixture(async fixture => {
  const { requests, subscribers, timers, messages, commands } = fixture;
  await fixture.emit('session_start');
  const original = subscribers[0];
  notify(original, 'native-one', 1, 'offered');
  await settle();
  expect(messages).toHaveLength(1);

  fixture.holdCallback = 'wake_validate';
  notify(original, 'native-one', 2, 'validating');
  await settle();
  const validating = fixture.callbacks.at(-1)!;
  expect(requests.at(-1)).toMatchObject({ method: 'wake_validate', notification_id: 'validating' });

  original.emit('exit', 1);
  notify(original, 'native-one', 4, 'old-pipe');
  await settle();
  expect(validating.killed).toBe(true);
  expect(timers.size).toBe(0);
  original.finish(1);
  notify(original, 'native-one', 5, 'old-pipe');
  await fixture.emit('turn_end');
  expect(subscribers).toHaveLength(1);
  const [retry] = timers.values();
  expect(retry.delay).toBe(250);
  fixture.holdCallback = undefined;
  retry.fire();
  await settle();

  expect(fixture.facts.filter(fact => fact.command === 'bind').map(fact => fact.event)).toEqual([
    { kind: 'bind', source: 'omp_extension', conversation_id: 'native-one', expected_revision: 0 },
  ]);
  expect(commands.filter(args => args[1] === 'agent-subscribe')).toEqual([
    ['capture', 'agent-subscribe', 'native-one'], ['capture', 'agent-subscribe', 'native-one'],
  ]);
  original.stdout.write('{"receiver_id":"stale-receiver"}\n');
  notify(original, 'native-one', 6, 'retired-process');
  validating.stdout.write('{"current":true}\n');
  notify(subscribers[1], 'native-one', 1, 'offered');
  notify(subscribers[1], 'native-one', 2, 'validating');
  notify(subscribers[1], 'foreign-session', 4, 'foreign');
  notify(subscribers[1], 'native-one', 3, 'fresh');
  notify(subscribers[1], 'native-one', 3, 'fresh');
  await settle();
  expect(requests.map(request => [request.method, request.notification_id])).toEqual([
    ['wake_validate', 'offered'], ['wake_outcome', 'offered'], ['wake_validate', 'validating'],
    ['wake_validate', 'fresh'], ['wake_outcome', 'fresh'],
  ]);
  expect(requests.at(-1)).toMatchObject({
    receiver_id: 'receiver', generation: 3, outcome: { state: 'unknown' },
  });
  expect(messages.map(message => message.details)).toEqual([{ id: 'offered', generation: 1 }, { id: 'fresh', generation: 3 }]);
}));

test('fail-fast subscribers stop at the retry cap and only a real prompt rearms the same binding', async () => withFixture(async fixture => {
  const { commands, subscribers, timers, warnings } = fixture;
  await fixture.emit('session_start');
  await fixture.emit('before_agent_start', { reason: 'prompt' });
  subscribers[0].emit('error', new Error('fixture spawn error'));
  expect(timers.size).toBe(0);
  subscribers[0].finish(1);
  await fixture.emit('before_agent_start', { reason: 'prompt' });
  expect(subscribers).toHaveLength(1);
  for (const delay of [250, 500, 1000, 2000, 4000]) {
    expect([...timers.values()].map(timer => timer.delay)).toEqual([delay]);
    const [retry] = timers.values();
    retry.fire();
    await settle(); // Even a successful handshake is not permission for an unbounded restart loop.
    subscribers.at(-1)!.finish(1);
  }
  expect(subscribers).toHaveLength(6);
  expect(timers.size).toBe(0);
  expect(warnings).toHaveLength(2);
  expect(warnings[1]).toContain('recovery exhausted');
  await fixture.emit('turn_end');
  await fixture.emit('before_agent_start', { reason: 'revive' });
  await fixture.emit('before_agent_start', { reason: 'prompt' }, 'subagent');
  expect(subscribers).toHaveLength(6);
  await fixture.emit('before_agent_start', { reason: 'prompt' });
  expect(subscribers).toHaveLength(7);
  expect(fixture.facts.filter(fact => fact.command === 'bind')).toHaveLength(1);
  expect(commands.filter(args => args[1] === 'prompt-submitted')).toHaveLength(1);
  subscribers.at(-1)!.finish(1);
  expect([...timers.values()].map(timer => timer.delay)).toEqual([250]);
}));

test('rebind and shutdown discard timers, drain the prior child, and cancel ambiguous outcomes', async () => withFixture(async fixture => {
  const { subscribers, requests, timers, messages } = fixture;
  await fixture.emit('session_start');
  subscribers[0].finish(1);
  const [oldRetry] = timers.values();
  fixture.session = 'native-two';
  await fixture.emit('session_switch');
  expect(timers.size).toBe(0);
  oldRetry.fire();
  expect(subscribers).toHaveLength(2);

  fixture.holdCallback = 'wake_outcome';
  const second = subscribers[1];
  notify(second, 'native-two', 1, 'ambiguous');
  await settle();
  const outcome = fixture.callbacks.at(-1)!;
  expect(requests.at(-1)).toMatchObject({ method: 'wake_outcome', outcome: { state: 'unknown' } });
  expect(messages).toHaveLength(1);
  fixture.deferSubscriberClose = true;
  fixture.session = 'native-three';
  const switching = fixture.emit('session_branch');
  notify(second, 'native-three', 2, 'stale-new-session');
  await settle();
  expect(second.killed).toBe(true);
  expect(outcome.killed).toBe(true);
  expect(subscribers).toHaveLength(2);
  expect(messages).toHaveLength(1);
  second.finish();
  await switching;
  expect(subscribers).toHaveLength(3);
  expect(timers.size).toBe(0);

  subscribers[2].finish(1);
  const [shutdownRetry] = timers.values();
  await fixture.emit('session_shutdown');
  expect(timers.size).toBe(0);
  shutdownRetry.fire();
  await fixture.emit('turn_end');
  expect(subscribers).toHaveLength(3);
  expect(requests).toHaveLength(2);
}));

test.each(['native-one', 'native-two'])('a switch to %s settles the lost receipt before binding the replacement', async replacement => withFixture(async fixture => {
  const { facts, subscribers, timers, warnings, requests } = fixture;
  fixture.holdFact = 'bind';
  const starting = fixture.emit('session_start');
  await settle();
  expect(subscribers).toHaveLength(0);
  expect(facts.map(fact => fact.command)).toEqual(['bind']);
  fixture.holdFact = undefined;
  fixture.session = replacement;
  const switching = fixture.emit('session_switch');
  await settle();
  expect(facts).toHaveLength(1);
  expect(facts[0].child.killed).toBe(false);
  facts[0].child.finish(1); // Core committed the old root, but the callback never returned its receipt.
  await Promise.all([starting, switching]);
  expect(requests).toEqual([{ method: 'whoami' }]);
  expect(facts.map(fact => fact.event)).toMatchObject([
    { conversation_id: 'native-one', expected_revision: 0 },
    { conversation_id: replacement, expected_revision: 1 },
  ]);
  expect(fixture.binding.conversation).toMatchObject({ id: replacement, generation: 2 });
  expect(subscribers).toHaveLength(1);
  expect(fixture.commands.filter(args => args[1] === 'agent-subscribe')).toEqual([
    ['capture', 'agent-subscribe', replacement],
  ]);

  fixture.holdFact = 'prompt-submitted';
  const prompting = fixture.emit('before_agent_start', { reason: 'prompt' });
  await settle();
  expect(facts.at(-1)?.command).toBe('prompt-submitted');
  await fixture.emit('session_shutdown');
  await prompting;
  expect(subscribers[0].killed).toBe(true);
  expect(facts.at(-1)?.child.killed).toBe(true);
  expect(timers.size).toBe(0);
  expect(warnings).toEqual([]);
}));

test('a lost bind receipt recovers only the exact authoritative root without revoking its generation', async () => withFixture(async fixture => {
  fixture.holdFact = 'bind';
  const starting = fixture.emit('session_start');
  await settle();
  fixture.holdFact = undefined;
  const committed = fixture.binding;
  // A stale read is not proof of no effect: the callback and server can progress independently.
  fixture.callbackResponse = '{"binding_revision":0,"conversation":null}\n';
  fixture.facts[0].child.finish(1);
  await starting;
  await fixture.emit('before_agent_start', { reason: 'prompt' });
  expect(fixture.subscribers).toHaveLength(0);
  expect(fixture.facts).toHaveLength(1);

  fixture.callbackResponse = JSON.stringify({ binding_revision: committed.revision,
    conversation: { ...committed.conversation, id: 'foreign-root' } }) + '\n';
  await fixture.emit('before_agent_start', { reason: 'prompt' });
  expect(fixture.subscribers).toHaveLength(0);
  expect(fixture.facts).toHaveLength(1);

  fixture.callbackResponse = undefined;
  await fixture.emit('before_agent_start', { reason: 'prompt' });
  await fixture.emit('before_agent_start', { reason: 'prompt' });
  expect(fixture.binding).toEqual(committed);
  expect(fixture.facts.map(fact => fact.command)).toEqual(['bind', 'prompt-submitted']);
  expect(fixture.subscribers).toHaveLength(1);
}));

test('only an explicit no-effect CAS miss recomputes the Omp bind at the newer revision', async () => withFixture(async fixture => {
  fixture.binding = { revision: 4, conversation: null };
  await fixture.emit('session_start');
  expect(fixture.facts.map(fact => fact.event?.expected_revision)).toEqual([0, 4]);
  expect(fixture.binding.conversation).toMatchObject({ id: fixture.session, generation: 5 });
  expect(fixture.requests).toEqual([]);
  expect(fixture.subscribers).toHaveLength(1);
}));

test('last-used model only follows successful owned root responses', async () => withFixture(async fixture => {
  const assistant = { role: 'assistant', stopReason: 'stop', provider: 'openrouter', api: 'openrouter',
    model: 'auto', upstreamModel: 'served-native', upstreamProvider: 'fixture' };
  const observations = () => fixture.facts.filter(fact => fact.command === 'model').map(fact => fact.event);
  await fixture.emit('session_start');
  await fixture.emit('turn_start');
  await fixture.emit('turn_end', { message: assistant }, 'subagent');
  expect(observations()).toEqual([]);
  await fixture.emit('turn_end', { message: { ...assistant, stopReason: 'error' } });
  expect(observations()).toEqual([]);
  await fixture.emit('turn_start');
  await fixture.emit('turn_end', { message: assistant });
  await settle();
  expect(observations()).toMatchObject([{ conversation: { id: 'native-one', generation: 1 },
    model: { kind: 'last_used', id: 'served-native', provider: 'fixture' } }]);
  await fixture.emit('turn_start');
  await fixture.emit('session_switch', { reason: 'resume' });
  await fixture.emit('turn_end', { message: assistant });
  expect(observations()).toHaveLength(1);
  await fixture.emit('turn_start');
  await fixture.emit('turn_end', { message: { ...assistant, upstreamModel: undefined } });
  await settle();
  expect(observations().at(-1)).toMatchObject({ conversation: { id: 'native-one', generation: 2 }, model: null });
}));

test('only the managed root registers one native catalog and reads the shared instructions and resource', async () => withFixture(async fixture => {
  await fixture.emit('session_start', {}, 'subagent');
  expect(fixture.commands).toEqual([]);
  expect(fixture.tools).toEqual([]);
  await Promise.all([fixture.emit('session_start'), fixture.emit('session_start')]);
  expect(fixture.mcpChildren).toHaveLength(1);
  expect(fixture.frames.map(frame => frame.method)).toEqual([
    'initialize', 'notifications/initialized', 'tools/list', 'resources/list',
  ]);
  expect(fixture.tools).toHaveLength(1);
  const [tool] = fixture.tools;
  expect(tool).toMatchObject({
    name: 'mcp__bkpr_whoami', description: 'Shared whoami', parameters: fixtureSchema,
    strict: false,
    loadMode: 'discoverable', approval: 'write', mcpServerName: 'bkpr', mcpToolName: 'whoami', mcpReadOnlyHint: true,
  });
  expect(process.env.BKPR_CAPTURE_TOKEN).toBeUndefined();
  await expect(fixture.emit('before_agent_start', { reason: 'revive', systemPrompt: ['Native'] })).resolves.toEqual({
    systemPrompt: ['Native', fixtureInstructions],
  });
  expect(await fixture.emit('before_agent_start', { reason: 'revive', systemPrompt: [fixtureInstructions] })).toBeUndefined();
  expect(await fixture.emit('before_agent_start', { reason: 'revive', systemPrompt: ['Child'] }, 'subagent')).toBeUndefined();
  await expect(tool.execute('child', {}, undefined, undefined, fixture.context('subagent'))).rejects.toThrow('live root');
  expect(fixture.frames).toHaveLength(4);
  await expect(tool.execute('root', { detail: true }, undefined, undefined, fixture.context())).resolves.toMatchObject({
    content: [{ type: 'text', text: '{"launch":"id"}' }],
    details: { structuredContent: { launch: 'id' } }, isError: false,
  });
  expect(fixture.frames.at(-1)).toMatchObject({
    method: 'tools/call', params: {
      name: 'whoami', arguments: { detail: true },
      _meta: { 'bkpr/ompConversation': { id: 'native-one', source: 'omp_extension', generation: 1 } },
    },
  });
  const resource = resourceHandlers.get('bkpr')!;
  const url = Object.assign(new URL(fixtureResource), { rawHost: 'agents' });
  await expect(resource.resolve(url, { sessionId: 'native-one' })).resolves.toMatchObject({
    url: fixtureResource, content: 'Rust resource text', contentType: 'text/plain',
  });
  const beforeDenied = fixture.frames.length;
  await expect(resource.resolve(url, { sessionId: 'child' })).rejects.toThrow('resource unavailable');
  await expect(resource.resolve(Object.assign(new URL('bkpr://other/usage'), { rawHost: 'other' }), {
    sessionId: 'native-one',
  })).rejects.toThrow('resource unavailable');
  fixture.suspended = true;
  await expect(resource.resolve(url, { sessionId: 'native-one' })).rejects.toThrow('resource unavailable');
  await expect(tool.execute('suspended', {}, undefined, undefined, fixture.context())).rejects.toThrow('live root');
  fixture.suspended = false;
  expect(fixture.frames).toHaveLength(beforeDenied);
  await fixture.emit('session_shutdown');
  expect(fixture.mcpChildren[0].closed).toBe(true);
  expect(resourceHandlers.has('bkpr')).toBe(false);
}));

test('URL help and completion use catalog metadata without reading resources or rebuilding tool metadata', async () => withFixture(async fixture => {
  await fixture.emit('session_start');
  const resource = resourceHandlers.get('bkpr')!;
  const host = { subagent: false, skillUriAccess: true, ruleCount: 0, securityEnabled: false, settingsApproval: false, outReplies: false };
  const ctx = { sessionId: 'native-one' };
  const toolMetadataLookups = fixture.toolMetadataLookups;
  const frameCount = fixture.frames.length;
  expect(resource.promptDoc!(host)).toContain('bkpr://control/guide');
  expect(resource.promptDoc!({ ...host, subagent: true })).toBeUndefined();
  expect(resource.promptReference!()).toContain(`${fixtureResource} (Agent usage)`);
  expect(resource.promptReference!()).toContain('bkpr://control/guide (Native control guide)');
  for (const prefix of ['', 'a', 'agents', 'agents/u']) {
    expect(await resource.complete!(prefix, ctx)).toEqual([
      { value: 'agents/usage', label: 'Agent usage' },
      { value: 'control/guide', label: 'Native control guide' },
    ]);
  }
  expect(await resource.complete!('', { sessionId: 'child' })).toEqual([]);
  expect(await resource.complete!('')).toEqual([]);
  fixture.suspended = true;
  expect(resource.promptDoc!(host)).toBeUndefined();
  expect(resource.promptReference!()).toBeUndefined();
  expect(await resource.complete!('', ctx)).toEqual([]);
  expect(fixture.toolMetadataLookups).toBe(toolMetadataLookups);
  expect(fixture.frames).toHaveLength(frameCount);
}));

test('a pending resource read cannot expose its contents after Omp suspends the tools', async () => withFixture(async fixture => {
  await fixture.emit('session_start');
  fixture.holdResource = true;
  const resource = resourceHandlers.get('bkpr')!;
  const pending = resource.resolve(Object.assign(new URL(fixtureResource), { rawHost: 'agents' }), { sessionId: 'native-one' });
  const read = fixture.frames.at(-1)!;
  expect(read).toMatchObject({ method: 'resources/read', params: { uri: fixtureResource } });
  fixture.suspended = true;
  fixture.reply(read.id!, { result: { contents: [{ uri: fixtureResource, mimeType: 'text/plain', text: 'Rust resource text' }] } });
  await expect(pending).rejects.toThrow('resource unavailable');
}));

test.each(['live', 'cancelled', 'replaced', 'unmounted'] as const)(
  'native Omp handles a late PNG with a %s tool context',
  async (state) => withFixture(async fixture => {
    fixture.mcpToolName = 'control';
    await fixture.emit('session_start');
    fixture.holdTools = true;
    const target = { pane_id: 'graphical-pane', session_instance_id: 'runtime', source_id: 'display', source_generation: 3 };
    const args = { operation: 'display.screenshot', arguments: { target } };
    const metadata = { target, width: 1, height: 1, geometry: { width: 1, height: 1, revision: 7 } };
    const text = { type: 'text', text: JSON.stringify(metadata) };
    const image = {
      type: 'image', mimeType: 'image/png',
      data: 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVQI12MQMgkDAAD4AJ0dST4nAAAAAElFTkSuQmCC',
    };
    const [tool] = fixture.tools;
    const cancel = new AbortController();
    const pending = tool.execute('image', args, cancel.signal, undefined, fixture.context());
    const outcome = pending.then(value => ({ value }), error => ({ error }));
    await settle();
    const request = fixture.frames.at(-1)!;
    if (state === 'cancelled') cancel.abort();
    if (state === 'replaced') {
      fixture.session = 'native-two';
      await fixture.emit('session_switch');
      fixture.session = 'native-one';
      await fixture.emit('session_switch');
    }
    if (state === 'unmounted') fixture.suspended = true;
    fixture.reply(request.id!, {
      result: { content: [text, image], isError: false },
    });
    const result = await outcome;
    if (state === 'live') {
      expect(result).toMatchObject({ value: { content: [text, image], isError: false } });
    } else {
      expect(result).toMatchObject({ error: expect.any(Error) });
    }
  }),
);

function uploadReceipt(id: string) {
  const structuredContent = { kind: 'attachment_uploaded', attachment: { id } };
  return { result: { content: [{ type: 'text', text: JSON.stringify(structuredContent) }], structuredContent, isError: false } };
}

test('native Omp calls cancel by request ID and preserve Rust receipts, errors and exact binding generations', async () => withFixture(async fixture => {
  fixture.mcpToolName = 'channel_upload';
  await fixture.emit('session_start');
  const [tool] = fixture.tools;
  const already = AbortSignal.abort();
  await expect(tool.execute('before', {}, already, undefined, fixture.context())).rejects.toThrow('before dispatch');
  expect(fixture.frames.filter(frame => frame.method === 'tools/call')).toHaveLength(0);

  fixture.holdTools = true;
  const cancel = new AbortController();
  const older = tool.execute('older', {}, cancel.signal, undefined, fixture.context());
  const olderOutcome = older.then(value => ({ value }), error => ({ error }));
  await settle();
  const first = fixture.frames.at(-1)!;
  const newer = tool.execute('newer', {}, undefined, undefined, fixture.context());
  await settle();
  const second = fixture.frames.at(-1)!;
  expect(second.id).toBeGreaterThan(first.id!);
  cancel.abort();
  expect(fixture.frames.at(-1)).toMatchObject({ method: 'notifications/cancelled', params: { requestId: first.id } });
  fixture.advanceMcpClock(29_000); // A Rust post-FIN receipt can take up to 30s.
  fixture.reply(second.id!, uploadReceipt('newer'));
  await expect(newer).resolves.toMatchObject({ details: { structuredContent: { attachment: { id: 'newer' } } } });
  fixture.reply(first.id!, uploadReceipt('older'));
  expect(await olderOutcome).toMatchObject({
    value: { details: { structuredContent: { attachment: { id: 'older' } } }, isError: false },
  });
  expect(fixture.frames.filter(frame => frame.method === 'notifications/cancelled').map(frame => frame.params.requestId))
    .toEqual([first.id]);

  const stale = tool.execute('stale', {}, undefined, undefined, fixture.context());
  await settle();
  const old = fixture.frames.at(-1)!;
  fixture.session = 'native-two';
  await fixture.emit('session_switch');
  expect(fixture.frames.at(-1)).toMatchObject({ method: 'notifications/cancelled', params: { requestId: old.id } });
  fixture.session = 'native-one';
  await fixture.emit('session_switch');
  fixture.reply(old.id!, { result: {
    content: [{ type: 'text', text: 'Rust cancellation outcome' }], structuredContent: { outcome_unknown: true }, isError: true,
  } });
  await expect(stale).resolves.toMatchObject({
    content: [{ type: 'text', text: 'Error: Rust cancellation outcome' }],
    details: { structuredContent: { outcome_unknown: true } }, isError: true,
  });
  fixture.holdTools = false;
  await tool.execute('new', {}, undefined, undefined, fixture.context());
  expect(fixture.frames.at(-1)?.params._meta).toEqual({
    'bkpr/ompConversation': { id: 'native-one', source: 'omp_extension', generation: 3 },
  });
  expect(fixture.mcpChildren).toHaveLength(1);
  expect(fixture.frames.filter(frame => frame.method === 'tools/call')).toHaveLength(4);
}));

test.each([
  { legacyMcp: true, deadline: 30_000 },
  { legacyMcp: false, deadline: 600_000 },
  { legacyMcp: false, mcpTimeoutMs: '1200', deadline: 1_200 },
])('tool cancellation follows the native Omp deadline ($deadline ms)', ({ deadline, ...policy }) => withFixture(async fixture => {
  await fixture.emit('session_start');
  fixture.holdTools = true;
  const [tool] = fixture.tools;
  const call = tool.execute('deadline', {}, undefined, undefined, fixture.context());
  await settle();
  const request = fixture.frames.at(-1)!;
  expect(request.method).toBe('tools/call');
  fixture.advanceMcpClock(deadline - 1);
  expect(fixture.frames.at(-1)).toBe(request);
  fixture.advanceMcpClock(1);
  expect(fixture.frames.at(-1)).toMatchObject({ method: 'notifications/cancelled', params: { requestId: request.id } });
  fixture.reply(request.id!, { result: { content: [{ type: 'text', text: 'Rust receipt' }], isError: false } });
  await expect(call).resolves.toMatchObject({ content: [{ type: 'text', text: 'Rust receipt' }] });
}, true, policy));

test('OMP_MCP_TIMEOUT_MS=0 leaves the tool running until Rust replies', async () => withFixture(async fixture => {
  await fixture.emit('session_start');
  fixture.holdTools = true;
  const [tool] = fixture.tools;
  const call = tool.execute('no-deadline', {}, undefined, undefined, fixture.context());
  const outcome = call.then(value => ({ value }), error => ({ error }));
  await settle();
  const request = fixture.frames.at(-1)!;
  expect(request.method).toBe('tools/call');
  fixture.advanceMcpClock(610_000);
  expect(fixture.frames.at(-1)).toBe(request);
  fixture.reply(request.id!, { result: { content: [{ type: 'text', text: 'Rust receipt' }], isError: false } });
  expect(await outcome).toMatchObject({ value: { content: [{ type: 'text', text: 'Rust receipt' }] } });
}, true, { mcpTimeoutMs: '0' }));

test('MCP shutdown cancels and drains before EOF, then awaits the child exit without killing it', async () => withFixture(async fixture => {
  fixture.mcpToolName = 'channel_upload';
  await fixture.emit('session_start');
  fixture.holdTools = true;
  fixture.deferMcpExit = true;
  const [child] = fixture.mcpChildren;
  const [tool] = fixture.tools;
  const call = tool.execute('upload-at-shutdown', {}, undefined, undefined, fixture.context());
  const outcome = call.then(value => ({ value }), error => ({ error }));
  await settle();
  const request = fixture.frames.at(-1)!;
  const shutdown = fixture.emit('session_shutdown');
  let stopped = false;
  void shutdown.then(() => { stopped = true; });
  await settle();
  expect(fixture.frames.at(-1)).toMatchObject({ method: 'notifications/cancelled', params: { requestId: request.id } });
  fixture.advanceMcpClock(6_000);
  expect(child.stdin.writableEnded).toBe(false);
  expect(child.killed).toBe(false);
  fixture.reply(request.id!, uploadReceipt('shutdown'));
  expect(await outcome).toMatchObject({
    value: { details: { structuredContent: { attachment: { id: 'shutdown' } } }, isError: false },
  });
  await settle();
  expect(child.stdin.readableEnded).toBe(true);
  expect(stopped).toBe(false);
  child.finish();
  await shutdown;
  fixture.advanceMcpClock(60_000);
  expect(child.killed).toBe(false);
  expect(fixture.frames.filter(frame => frame.method === 'notifications/cancelled').map(frame => frame.params.requestId))
    .toEqual([request.id]);
}));

test('MCP shutdown force-kills only a child that fails to drain and then ignores EOF', async () => withFixture(async fixture => {
  await fixture.emit('session_start');
  fixture.holdTools = true;
  fixture.deferMcpExit = true;
  const [child] = fixture.mcpChildren;
  const [tool] = fixture.tools;
  const call = tool.execute('unresponsive', {}, undefined, undefined, fixture.context());
  const outcome = call.then(value => ({ value }), error => ({ error }));
  await settle();
  const shutdown = fixture.emit('session_shutdown');
  await settle();
  fixture.advanceMcpClock(30_000);
  expect(child.stdin.writableEnded).toBe(false);
  expect(child.killed).toBe(false);
  fixture.advanceMcpClock(30_000);
  await shutdown;
  expect(child.stdin.writableEnded).toBe(true);
  expect(child.killed).toBe(true);
  expect(child.closed).toBe(true);
  expect(await outcome).toMatchObject({ error: expect.objectContaining({ message: expect.stringContaining('outcome unknown, do not replay') }) });
  expect(fixture.frames.filter(frame => frame.method === 'tools/call')).toHaveLength(1);
}));

test('MCP disconnection fails an in-flight call without replay or restarting the child', async () => withFixture(async fixture => {
  await fixture.emit('session_start');
  fixture.holdTools = true;
  const [tool] = fixture.tools;
  const call = tool.execute('ambiguous', {}, undefined, undefined, fixture.context());
  await settle();
  expect(fixture.frames.at(-1)?.method).toBe('tools/call');
  fixture.mcpChildren[0].finish(1);
  await expect(call).rejects.toThrow('outcome unknown, do not replay');
  await expect(tool.execute('later', {}, undefined, undefined, fixture.context())).rejects.toThrow('unavailable before dispatch');
  expect(fixture.mcpChildren).toHaveLength(1);
  expect(fixture.frames.filter(frame => frame.method === 'tools/call')).toHaveLength(1);
}));

test('native name collision never replaces an existing tool or starts duplicate registrations', async () => withFixture(async fixture => {
  fixture.occupiedTools.push('mcp__bkpr_whoami');
  await fixture.emit('session_start');
  await fixture.emit('session_start');
  expect(fixture.tools).toEqual([]);
  expect(resourceHandlers.size).toBe(0);
  expect(fixture.mcpChildren).toHaveLength(1);
  expect(fixture.mcpChildren[0].closed).toBe(true);
  expect(fixture.warnings).toEqual([expect.stringContaining('Bkpr tool name already registered: mcp__bkpr_whoami')]);
}));

test('unmanaged Omp installs no live tools, callbacks or resource handlers', async () => withFixture(async fixture => {
  await fixture.emit('session_start');
  await fixture.emit('before_agent_start', { reason: 'prompt', systemPrompt: ['Native'] });
  expect(fixture.commands).toEqual([]);
  expect(fixture.tools).toEqual([]);
  expect(resourceHandlers.size).toBe(0);
}, false));

test('main Omp response metadata publishes passive limits and ignores subagent callbacks', async () => {
  await withFixture(async fixture => {
    fixture.provider = 'anthropic';
    await fixture.emit('session_start');
    const headers = {
      'anthropic-ratelimit-unified-5h-utilization': '0.34',
      'anthropic-ratelimit-unified-5h-reset': '2000000000',
      'anthropic-ratelimit-unified-7d-utilization': '0.82',
      'anthropic-ratelimit-unified-7d_oi-utilization': '0.12',
    };
    await fixture.emit('after_provider_response', { status: 200, headers });
    await settle();
    expect(fixture.usage.at(-1)).toMatchObject({
      active: [{ provider_id: 'anthropic', account_id: null }],
      accounts: [{ observation: { state: 'available', windows: [
        { id: 'unified:5h', used: 0.34, resets_at_ms: 2000000000000 },
        { id: 'unified:7d', used: 0.82 }, { id: 'unified:7d_oi', used: 0.12 },
      ] } }],
    });
    const published = fixture.usage.length;
    await fixture.emit('after_provider_response', { status: 200, headers }, 'subagent');
    await settle();
    expect(fixture.usage).toHaveLength(published);
    expect(fixture.requests).toEqual([]);
    const observed = structuredClone((fixture.usage.at(-1)!.accounts as Record<string, unknown>[])[0]);
    fixture.provider = 'openai-codex';
    await fixture.emit('before_agent_start', { reason: 'revive', systemPrompt: [] });
    await settle();
    expect(fixture.usage.at(-1)!.active).toEqual([{ provider_id: 'openai-codex', account_id: null }]);
    expect((fixture.usage.at(-1)!.accounts as { account: { provider_id: string } }[]).find(row => row.account.provider_id === 'anthropic')).toEqual(observed);
  });
});

test('native Omp quota reads include unselected providers, withdraw absent accounts and discard late results after shutdown', async () => {
  await withFixture(async fixture => {
    const sample = (provider: string, accountId: string, credentialId: number, used: number, fetchedAt: number): UsageReport => ({
      provider, fetchedAt, metadata: { accountId, credentialId },
      limits: [{ id: 'native-window', label: 'Native window', scope: { provider },
        window: { id: 'native-period', label: 'Native period', durationMs: 18000000, resetsAt: 2000000000000 },
        amount: { unit: 'percent', used } }],
    });
    let reports = [sample('anthropic', 'account-a', 17, 34, 1234000), sample('openai-codex', 'account-b', 20, 61, 1235000)];
    let gate: { promise: Promise<UsageReport[]>; resolve(value: UsageReport[]): void } | undefined;
    const signals: AbortSignal[] = [];
    fixture.provider = 'anthropic';
    fixture.authStorage = { usage: {
      async reports(options) {
        signals.push(options.signal!);
        if (gate) return gate.promise;
        return options.provider ? reports.filter(report => report.provider === options.provider) : reports;
      },
      providerFor: provider => ({ id: provider }),
    }, sessions: { sticky: () => ({ credentialId: 17 }) } };
    await fixture.emit('session_start');
    await settle();
    const first = fixture.usage.at(-1)!;
    expect(first.active).toEqual([{ provider_id: 'anthropic', account_id: 'account-a', local_id: '17' }]);
    expect((first.accounts as { account: { provider_id: string }; observed_at_ms: number; observation: unknown }[])
      .find(row => row.account.provider_id === 'openai-codex')).toMatchObject({
        observed_at_ms: 1235000, observation: { windows: [{ used: 0.61, resets_at_ms: 2000000000000 }] },
      });
    reports = [sample('anthropic', 'account-a', 17, 42, 1236000)];
    await fixture.emit('after_provider_response', { status: 200, headers: {} });
    await settle();
    expect((fixture.usage.at(-1)!.accounts as { account: { provider_id: string } }[]).map(row => row.account.provider_id)).toEqual(['anthropic']);
    expect(fixture.usage.at(-1)!.accounts).toMatchObject([{ observed_at_ms: 1236000, observation: { windows: [{ used: 0.42 }] } }]);
    gate = Promise.withResolvers<UsageReport[]>();
    await fixture.emit('after_provider_response', { status: 200, headers: {} });
    await settle();
    const published = fixture.usage.length;
    await fixture.emit('session_shutdown');
    expect(signals.at(-1)!.aborted).toBe(true);
    gate.resolve([sample('anthropic', 'account-a', 17, 99, 1237000)]);
    await settle();
    expect(fixture.usage).toHaveLength(published);
  });
});

test('launch-scoped quota facts do not depend on MCP tool or native conversation admission', async () => withFixture(async fixture => {
  fixture.provider = 'anthropic';
  fixture.authStorage = { usage: {
    async reports() { return [{ provider: 'anthropic', fetchedAt: 1234, metadata: { credentialId: 17, accountId: 'native-account' },
      limits: [{ id: 'native-cap', label: 'Native cap', scope: { provider: 'anthropic' },
        amount: { unit: 'requests', limit: 100 } }] }]; },
    providerFor: provider => ({ id: provider }),
  }, sessions: { sticky: () => ({ credentialId: 17 }) } };
  discoverNativeMcp.mockResolvedValueOnce({ configs: { BKPR: { command: '/private/fixture/foreign' } }, sources: {} });
  await fixture.emit('session_start');
  await settle();
  expect(fixture.tools).toEqual([]);
  expect(fixture.facts).toEqual([]);
  expect(fixture.usage.at(-1)).toMatchObject({ accounts: [{ account: { account_id: 'native-account' },
    observation: { state: 'available', windows: [{ used: null, limit: 100 }] } }] });
}));

test('native Omp Codex aliases and merged credential rows retain exact sticky A/B selection without refreshing measurements', async () => withFixture(async fixture => {
  const sample = (credentialId: number, accountId: string): UsageReport => ({
    provider: 'openai-codex', fetchedAt: 1234000, metadata: { credentialId, accountId, email: 'same-login@example.invalid' },
    limits: [{ id: 'native', label: 'Native', scope: { provider: 'openai-codex' }, amount: { unit: 'requests', limit: 10 } }],
  });
  let credentialId = 18;
  let reads = 0;
  const stickyLookups: [string, string | undefined][] = [];
  fixture.provider = 'native-codex-alias';
  fixture.authStorage = { usage: {
    async reports() {
      reads++;
      return [sample(17, 'opaque-account-A'), sample(18, 'opaque-account-A'), sample(20, 'opaque-account-B')];
    },
    providerFor: () => ({ id: 'openai-codex' }),
  }, sessions: { sticky(provider, sessionId) {
    stickyLookups.push([provider, sessionId]);
    return { credentialId };
  } } };
  await fixture.emit('session_start');
  await settle();
  expect(fixture.usage.at(-1)!.active).toMatchObject([{ provider_id: 'openai-codex', account_id: 'opaque-account-A' }]);
  const original = fixture.usage.at(-1)!.accounts;
  credentialId = 20;
  await fixture.emit('before_agent_start', { reason: 'revive', systemPrompt: [] });
  await settle();
  expect(fixture.usage.at(-1)!.active).toMatchObject([{ provider_id: 'openai-codex', account_id: 'opaque-account-B' }]);
  expect(fixture.usage.at(-1)!.accounts).toEqual(original);
  expect(reads).toBe(1);
  expect(stickyLookups.every(([provider, sessionId]) => provider === 'native-codex-alias' && sessionId === fixture.session)).toBe(true);
}));

test('native Omp sticky selection uses local observation keys only when native account identity is unknown', async () => withFixture(async fixture => {
  let credentialId: number | undefined = 17;
  fixture.provider = 'openai-codex';
  fixture.authStorage = { usage: {
    async reports() { return [17, 18].map(id => ({
      provider: 'openai-codex', fetchedAt: 1234000, metadata: { credentialId: id, email: 'same-login@example.invalid' },
      limits: [{ id: 'native', label: 'Native', scope: { provider: 'openai-codex' }, amount: { unit: 'requests', limit: 10 } }],
    })); },
    providerFor: provider => ({ id: provider }),
  }, sessions: { sticky: () => credentialId === undefined ? undefined : ({ credentialId }) } };
  await fixture.emit('session_start');
  await settle();
  expect(fixture.usage.at(-1)!.active).toEqual([{ provider_id: 'openai-codex', account_id: null, local_id: '17' }]);
  credentialId = 18;
  await fixture.emit('before_agent_start', { reason: 'revive', systemPrompt: [] });
  await settle();
  expect(fixture.usage.at(-1)!.active).toEqual([{ provider_id: 'openai-codex', account_id: null, local_id: '18' }]);
  credentialId = undefined;
  await fixture.emit('before_agent_start', { reason: 'revive', systemPrompt: [] });
  await settle();
  expect(fixture.usage.at(-1)!.active).toEqual([{ provider_id: 'openai-codex', account_id: null }]);
  expect(fixture.usage.at(-1)!.accounts).toMatchObject([
    { account: { account_id: null, local_id: '17' }, observed_at_ms: 1234000 },
    { account: { account_id: null, local_id: '18' }, observed_at_ms: 1234000 },
  ]);
}));

test('one native sticky credential cannot pick the first of conflicting known account bindings', async () => withFixture(async fixture => {
  fixture.provider = 'openai-codex';
  fixture.authStorage = { usage: {
    async reports() { return ['opaque-A', 'opaque-B'].map(accountId => ({
      provider: 'openai-codex', fetchedAt: 1234000, metadata: { accountId, credentialId: 17 },
      limits: [{ id: 'native', label: 'Native', scope: { provider: 'openai-codex' }, amount: { unit: 'requests', limit: 10 } }],
    })); },
    providerFor: provider => ({ id: provider }),
  }, sessions: { sticky: () => ({ credentialId: 17 }) } };
  await fixture.emit('session_start');
  await settle();
  expect(fixture.usage.at(-1)!.active).toEqual([{ provider_id: 'openai-codex', account_id: null }]);
  expect((fixture.usage.at(-1)!.accounts as { account: { account_id: string } }[]).map(row => row.account.account_id)).toEqual(['opaque-A', 'opaque-B']);
}));

type SignedRow = { account: { account_id: string | null }; observation: { state: string; windows: { label: string; used: number | null; limited?: boolean | null }[] } };

async function withSignedCodex(run: (codex: {
  report(credentialId: number, accountId: string, limits: UsageReport['limits'], fetchedAt?: number): UsageReport;
  limit(slot: string, days: number, used: number | undefined, scope?: Record<string, unknown>): UsageReport['limits'][number];
  native(reports: UsageReport[] | undefined): void;
  model(provider: string | undefined): void;
  respond(credentialId?: number, headers?: Record<string, string>): Promise<Record<string, Record<string, number | null>>>;
  rows(): SignedRow[];
}) => Promise<void>): Promise<void> {
  await withFixture(async fixture => {
    let reports: UsageReport[] | undefined;
    let model: string | undefined = 'codex-alias';
    fixture.provider = 'codex-alias';
    fixture.authStorage = { usage: {
      async reports() {
        if (!reports) throw new Error('native quota query failed');
        return reports;
      },
      providerFor: provider => ({ id: provider === 'codex-alias' ? 'openai-codex' : provider }),
    }, sessions: { sticky: () => ({ credentialId: 17 }) } };
    const context = fixture.context;
    fixture.context = kind => ({ ...context(kind), model: model ? { provider: model } : undefined });
    const rows = (): SignedRow[] => (fixture.usage.at(-1)!.accounts as SignedRow[]).filter(row => row.observation.state === 'available');
    await run({
      report: (credentialId, accountId, limits, fetchedAt = 1234000) => ({
        provider: 'openai-codex', fetchedAt, metadata: { credentialId, accountId }, limits }),
      limit: (slot, days, used, scope = {}) => ({ id: `openai-codex:${slot}`, label: `${days}d`,
        scope: { provider: 'openai-codex', windowId: `${days}d`, shared: true, ...scope },
        window: { id: `${days}d`, label: `${days} days`, durationMs: days * 86400000 },
        amount: { unit: 'percent' as const, ...(used === undefined ? {} : { used }) }, status: 'exhausted' as const }),
      native(value) { reports = value; },
      model(value) { model = value; },
      async respond(credentialId, headers = { 'x-codex-primary-used-percent': '3', 'x-codex-primary-window-minutes': '10080',
        'x-codex-secondary-used-percent': '0', 'x-codex-secondary-window-minutes': '0' }) {
        await fixture.emit('after_provider_response', { status: 200, credentialId, headers });
        await settle();
        return Object.fromEntries(rows().map(row => [String(row.account.account_id),
          Object.fromEntries(row.observation.windows.map(window => [window.label, window.used]))]));
      },
      rows,
    });
  });
}

test('an Omp response joins an account only when its signer has one unambiguous native report', async () => withSignedCodex(async codex => {
  const weekly = [codex.limit('primary', 7, 3)];
  const separate = { primary: 0.03 };
  codex.native([codex.report(17, 'A', weekly)]);
  expect(await codex.respond(17)).toEqual({ A: { '7d': 0.03 } });
  expect(await codex.respond(18)).toEqual({ A: { '7d': 0.03 }, null: separate });
  expect(await codex.respond(17)).toEqual({ A: { '7d': 0.03 } });
  // Older hooks omit the signer; the matching sticky credential is not evidence.
  expect(await codex.respond()).toEqual({ A: { '7d': 0.03 }, null: separate });
  // Without the request's own model, the current selection is not evidence either.
  codex.model(undefined);
  expect(await codex.respond(17)).toEqual({ A: { '7d': 0.03 }, null: separate });
  codex.model('codex-alias');
  codex.native([codex.report(17, 'A', weekly), codex.report(18, 'B', [codex.limit('primary', 7, 40)])]);
  expect(await codex.respond(18)).toEqual({ A: { '7d': 0.03 }, B: { '7d': 0.03 } });
  expect(await codex.respond(17)).toEqual({ A: { '7d': 0.03 }, B: { '7d': 0.4 } });
  codex.native([codex.report(17, 'A', weekly), codex.report(17, 'B', weekly)]);
  expect(await codex.respond(17)).toEqual({ A: { '7d': 0.03 }, B: { '7d': 0.03 }, null: separate });
  codex.native([codex.report(17, 'A', [...weekly, codex.limit('extra', 7, 9, { accountId: 'B' })])]);
  expect(await codex.respond(17)).toEqual({ A: { '7d': 0.03 }, B: { '7d': 0.09 }, null: separate });
  codex.native([codex.report(17, 'A', [])]);
  expect(await codex.respond(17)).toEqual({ null: separate });
  codex.native(undefined);
  expect(await codex.respond(17)).toEqual({ null: separate });
}));

test('a signed Omp response keeps every window and the newest measurement of each', async () => withSignedCodex(async codex => {
  const headers = { 'x-codex-primary-used-percent': '21', 'x-codex-primary-window-minutes': '1440',
    'x-codex-secondary-used-percent': '50', 'x-codex-secondary-window-minutes': '10080' };
  const daily = codex.limit('primary', 1, 90);
  const weekly = codex.limit('secondary', 7, 50);
  const future = Date.now() + 3600000;
  // Fully covered by a newer report.
  codex.native([codex.report(17, 'A', [daily, weekly], future)]);
  expect(await codex.respond(17, headers)).toEqual({ A: { '1d': 0.9, '7d': 0.5 } });
  // Unchanged or throttled native report: the newer header value wins, and stale status goes with the old one.
  codex.native([codex.report(17, 'A', [daily, weekly])]);
  expect(await codex.respond(17, headers)).toEqual({ A: { '1d': 0.21, '7d': 0.5 } });
  expect(codex.rows()[0].observation.windows.map(window => window.limited)).toEqual([null, true]);
  // Incomplete report: the missing window is added.
  codex.native([codex.report(17, 'A', [weekly], future)]);
  expect(await codex.respond(17, headers)).toEqual({ A: { '7d': 0.5, primary: 0.21 } });
  // The same slot with another duration is another window.
  codex.native([codex.report(17, 'A', [codex.limit('primary', 7, 50)], future)]);
  expect(await codex.respond(17, headers)).toEqual({ A: { '7d': 0.5, primary: 0.21, secondary: 0.5 } });
  // Several or narrower scopes in one slot: neither window is updated and nothing is added to the account.
  const first = { ...codex.limit('primary', 1, 90, { orgId: 'org-1' }), label: 'first' };
  const second = { ...codex.limit('primary', 1, 10, { orgId: 'org-2' }), label: 'second' };
  codex.native([codex.report(17, 'A', [first, second, weekly])]);
  const separate = { primary: 0.21, secondary: 0.5 };
  expect(await codex.respond(17, headers)).toEqual({ A: { first: 0.9, second: 0.1, '7d': 0.5 }, null: separate });
  codex.native([codex.report(17, 'A', [daily, { ...daily, label: 'shared', scope: { ...daily.scope, shared: false } }])]);
  expect(await codex.respond(17, headers)).toEqual({ A: { '1d': 0.9, shared: 0.9 }, null: separate });
  codex.native([codex.report(17, 'A', [codex.limit('primary', 1, 90, { projectId: 'project-1' })])]);
  expect(await codex.respond(17, headers)).toEqual({ A: { '1d': 0.9 }, null: separate });
  // A real 0% window is a measurement; an empty slot is not.
  codex.native([codex.report(17, 'A', [daily, weekly])]);
  expect(await codex.respond(17, { ...headers, 'x-codex-primary-used-percent': '0' })).toEqual({ A: { '1d': 0, '7d': 0.5 } });
  expect(await codex.respond(17, { ...headers, 'x-codex-primary-used-percent': '0', 'x-codex-primary-window-minutes': '0' }))
    .toEqual({ A: { '1d': 0.9, '7d': 0.5 } });
  // A limit without a quantity takes the header's measurement.
  codex.native([codex.report(17, 'A', [codex.limit('primary', 1, undefined), weekly], future)]);
  expect(await codex.respond(17, headers)).toEqual({ A: { '1d': 0.21, '7d': 0.5 } });
}));
