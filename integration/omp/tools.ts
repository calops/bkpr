import type { ExtensionAPI, ExtensionContext, ToolDefinition } from '@oh-my-pi/pi-coding-agent';
import type { ProtocolHandler } from '@oh-my-pi/pi-coding-agent/internal-urls';
import { spawn } from 'node:child_process';
import type { Json, NativeCallbacks } from '../shared/native.ts';

const MAX_REQUEST = 1024 * 1024;
const MAX_RESPONSE = 16 * 1024 * 1024;
const MAX_PENDING = 8; // Shared Rust MCP admission limit.
const CANCEL_DRAIN_MS = 5_000;

export type OmpBinding = { id: string; source: 'omp_extension'; generation: number };
export type OmpToolSelection = { binding: OmpBinding; lifetime: AbortController };
export type OmpToolAdapter = { instructions: string; close(): Promise<void> };

function object(value: unknown): Json {
  if (!value || typeof value !== 'object' || Array.isArray(value)) throw new Error('expected a Bkpr MCP object');
  return value as Json;
}

/** Private stdio subset for the shared Rust MCP; Omp's two native transports have no common API. */
function openMcp(native: NativeCallbacks) {
  const child = spawn(native.program, ['capture', 'mcp', '--harness', 'omp'], {
    env: native.environment, stdio: ['pipe', 'pipe', 'pipe'],
  });
  const finished = Promise.withResolvers<void>();
  type Pending = { finish(error?: Error, value?: Json): void };
  const pending = new Map<number, Pending>();
  let nextId = 0;
  let closed = false;
  let chunks: Buffer[] = [];
  let length = 0;
  const disconnect = (): void => {
    if (closed) return;
    closed = true;
    chunks = [];
    for (const wait of pending.values()) wait.finish(new Error('Bkpr MCP disconnected after dispatch; outcome unknown, do not replay mutations'));
    child.stdin.destroy();
    child.kill('SIGKILL');
  };
  child.stderr.resume(); // Diagnostics from the credential-bearing child never enter model context.
  child.stdin.on('error', disconnect);
  child.stdout.on('error', disconnect);
  child.on('error', disconnect);
  child.once('close', () => { disconnect(); finished.resolve(); });
  child.stdout.on('data', (data: Buffer) => {
    for (let offset = 0; !closed && offset < data.length;) {
      const newline = data.indexOf(10, offset);
      const end = newline < 0 ? data.length : newline;
      const chunk = data.subarray(offset, end);
      length += chunk.length;
      if (length + 1 > MAX_RESPONSE) { disconnect(); return; }
      if (newline < 0) { chunks.push(chunk); return; }
      if (chunks.length) chunks.push(chunk);
      const frame = chunks.length ? Buffer.concat(chunks, length) : chunk;
      chunks = [];
      length = 0;
      offset = newline + 1;
      try {
        const response = object(JSON.parse(frame.toString('utf8')));
        if (response.jsonrpc !== '2.0' || typeof response.id !== 'number' ||
            !Number.isSafeInteger(response.id) || response.id < 1 || response.id > nextId ||
            Object.hasOwn(response, 'error') === Object.hasOwn(response, 'result')) throw new Error('invalid MCP frame');
        const waiter = pending.get(response.id);
        if (!waiter) continue; // An expired request can still return a late receipt.
        if (Object.hasOwn(response, 'error')) {
          const { message } = object(response.error);
          if (typeof message !== 'string') throw new Error('invalid MCP error');
          waiter.finish(new Error(message));
        } else {
          waiter.finish(undefined, object(response.result));
        }
      } catch { disconnect(); }
    }
  });

  const notify = (method: string, params = {}): void => {
    if (closed) throw new Error('Bkpr MCP unavailable before dispatch');
    child.stdin.write(JSON.stringify({ jsonrpc: '2.0', method, params }) + '\n');
  };
  const request = (method: string, params: Json, signal: AbortSignal, timeoutMs = 5_000): Promise<Json> => {
    if (signal.aborted) throw new Error('Bkpr request cancelled before dispatch');
    if (closed) throw new Error('Bkpr MCP unavailable before dispatch; relaunch the managed Omp session');
    if (pending.size >= MAX_PENDING || child.stdin.writableNeedDrain) throw new Error('Bkpr MCP request capacity exceeded before dispatch');
    const id = nextId + 1;
    const frame = JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n';
    if (Buffer.byteLength(frame) > MAX_REQUEST) throw new Error('Bkpr MCP request exceeds limit before dispatch');
    nextId = id;
    const { promise, resolve, reject } = Promise.withResolvers<Json>();
    const cancel = (): void => {
      clearTimeout(timer);
      signal.removeEventListener('abort', cancel);
      if (method !== 'tools/call') {
        finish(new Error('Bkpr MCP request interrupted'));
        return;
      }
      // Rust owns the cancellation boundary: an attachment FIN may already have a definitive receipt.
      timer = setTimeout(() => finish(new Error('Bkpr request cancelled after dispatch; outcome unknown, do not replay mutations')), CANCEL_DRAIN_MS);
      try { notify('notifications/cancelled', { requestId: id }); }
      catch { disconnect(); }
    };
    const finish = (error?: Error, value?: Json): void => {
      pending.delete(id);
      clearTimeout(timer);
      signal.removeEventListener('abort', cancel);
      if (error) reject(error); else resolve(value!);
    };
    let timer = setTimeout(cancel, timeoutMs);
    pending.set(id, { finish });
    signal.addEventListener('abort', cancel, { once: true });
    try { child.stdin.write(frame); }
    catch { disconnect(); }
    return promise;
  };
  return {
    request, notify,
    async close() { disconnect(); await finished.promise; },
  };
}

function toolResult(name: string, reply: Json) {
  if (!Array.isArray(reply.content) || reply.content.length !== 1 || typeof reply.isError !== 'boolean') {
    throw new Error('Malformed Bkpr tool response after dispatch; outcome unknown, do not replay mutations');
  }
  const block = object(reply.content[0]);
  if (block.type !== 'text' || typeof block.text !== 'string') {
    throw new Error('Malformed Bkpr tool content after dispatch; outcome unknown, do not replay mutations');
  }
  const isError = reply.isError;
  return {
    content: [{ type: 'text' as const, text: isError ? `Error: ${block.text}` : block.text }],
    details: { serverName: 'bkpr', mcpToolName: name, isError, rawContent: reply.content, structuredContent: reply.structuredContent },
    isError,
  };
}

/** Install Bkpr's shared tools and read-only resources via Omp's public native extension APIs. */
export async function registerBkprTools(
  pi: ExtensionAPI,
  native: NativeCallbacks,
  select: (ctx: ExtensionContext) => Promise<OmpToolSelection | undefined>,
  active: () => OmpToolSelection | undefined,
  lifetime: AbortSignal,
): Promise<OmpToolAdapter> {
  const [{ normalizeSchemaForMCP }, { InternalUrlRouter }] = await Promise.all([
    import('@oh-my-pi/pi-ai/utils/schema'), import('@oh-my-pi/pi-coding-agent/internal-urls'),
  ]);
  lifetime.throwIfAborted();
  const router = InternalUrlRouter.instance();
  const mcp = openMcp(native);
  let resourceHandler: ProtocolHandler | undefined;
  const close = async (): Promise<void> => {
    if (resourceHandler && router.getHandler('bkpr') === resourceHandler) router.unregister('bkpr');
    await mcp.close();
  };
  try {
    const init = await mcp.request('initialize', {
      protocolVersion: '2025-11-25', capabilities: {}, clientInfo: { name: 'bkpr-omp-extension', version: '1' },
    }, lifetime);
    if (init.protocolVersion !== '2025-11-25' || object(init.serverInfo).name !== 'bkpr' || typeof init.instructions !== 'string') {
      throw new Error('invalid Bkpr MCP initialization');
    }
    mcp.notify('notifications/initialized');
    const [toolList, resourceList] = await Promise.all([
      mcp.request('tools/list', {}, lifetime), mcp.request('resources/list', {}, lifetime),
    ]);
    lifetime.throwIfAborted();
    if (!Array.isArray(toolList.tools) || !Array.isArray(resourceList.resources) || toolList.nextCursor || resourceList.nextCursor) {
      throw new Error('invalid Bkpr MCP catalog');
    }
    const occupied = new Set(pi.getAllTools().map(tool => tool.name));
    const owned = new Map<string, ToolDefinition['parameters']>();
    const tools = toolList.tools.map(value => {
      const { name, description, inputSchema, annotations } = object(value);
      if (typeof name !== 'string' || name.length > 54 || name.startsWith('bkpr_') || !/^[a-z]+(?:_[a-z]+)*$/u.test(name) ||
          typeof description !== 'string' || object(inputSchema).type !== 'object') {
        throw new Error('invalid Bkpr MCP tool');
      }
      // Omp's canonical registry key uses one separator after the server name; its native alias handles the double spelling.
      const publicName = `mcp__bkpr_${name}`;
      if (occupied.has(publicName) || owned.has(publicName)) throw new Error(`Bkpr tool name already registered: ${publicName}`);
      const readOnly = annotations !== undefined && object(annotations).readOnlyHint === true;
      const parameters = normalizeSchemaForMCP(inputSchema) as ToolDefinition['parameters'];
      owned.set(publicName, parameters);
      return { name, publicName, description, parameters, readOnly };
    });
    if (!tools.length) throw new Error('Bkpr MCP did not provide its authenticated tool catalog');
    const mounted = (name?: string): boolean => pi.getAllTools().some(tool =>
      tool.mcpServerName === 'bkpr' && (name === undefined || name === tool.name) &&
      owned.has(tool.name) && owned.get(tool.name) === tool.parameters);

    const resources = new Map<string, { label: string; mime: 'text/plain' | 'text/markdown' }>();
    for (const value of resourceList.resources) {
      const { uri, name, mimeType } = object(value);
      if (typeof uri !== 'string' || !/^bkpr:\/\/[a-z]+\/[a-z]+$/u.test(uri) || typeof name !== 'string' ||
          (mimeType !== 'text/plain' && mimeType !== 'text/markdown') || resources.has(uri)) throw new Error('invalid Bkpr MCP resource');
      resources.set(uri, { label: name, mime: mimeType });
    }
    const root = (id: string | undefined) => {
      const selection = active();
      return id !== undefined && id === selection?.binding.id && !selection.lifetime.signal.aborted && mounted() ? selection : undefined;
    };
    if (router.getHandler('bkpr')) throw new Error('Omp already owns a bkpr:// handler');
    resourceHandler = {
      scheme: 'bkpr', spec: { backing: 'virtual', selectors: 'opaque', immutable: true },
      async complete(_query, ctx) {
        if (!root(ctx?.sessionId)) return [];
        return Array.from(resources, ([uri, { label }]) => ({ value: uri.slice('bkpr://'.length), label }));
      },
      async resolve(url, ctx) {
        const selection = root(ctx?.sessionId);
        const uri = url.rawHref ?? url.href;
        const descriptor = resources.get(uri);
        if (!selection || !descriptor) throw new Error('Bkpr resource unavailable in this Omp conversation');
        const signal = ctx?.signal ? AbortSignal.any([ctx.signal, selection.lifetime.signal]) : selection.lifetime.signal;
        const reply = await mcp.request('resources/read', { uri }, signal);
        signal.throwIfAborted();
        const [item] = Array.isArray(reply.contents) ? reply.contents : [];
        if (item?.uri !== uri || item.mimeType !== descriptor.mime || typeof item.text !== 'string') throw new Error('invalid Bkpr MCP resource contents');
        return { url: uri, content: item.text, contentType: descriptor.mime };
      },
    };
    router.register(resourceHandler);
    for (const tool of tools) {
      pi.registerTool({
        name: tool.publicName, label: `Bkpr ${tool.name}`, description: tool.description, parameters: tool.parameters,
        approval: 'write', loadMode: 'discoverable', mcpServerName: 'bkpr', mcpToolName: tool.name, mcpReadOnlyHint: tool.readOnly,
        async execute(_id, args, toolSignal, _update, ctx) {
          if (toolSignal?.aborted || lifetime.aborted) throw new Error('Bkpr tool cancelled before dispatch');
          const selection = await select(ctx);
          if (!selection || !mounted(tool.publicName)) throw new Error('Bkpr tools belong only to this live root conversation');
          const signal = toolSignal ? AbortSignal.any([toolSignal, selection.lifetime.signal]) : selection.lifetime.signal;
          const reply = await mcp.request('tools/call', {
            name: tool.name, arguments: args, _meta: { 'bkpr/ompConversation': selection.binding },
          }, signal, 30_000);
          return toolResult(tool.name, reply);
        },
      });
    }
    return { instructions: init.instructions, close };
  } catch (error) {
    await close();
    throw error;
  }
}
