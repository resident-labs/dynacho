async function runBoxedScript(source) {
  const { Socket } = require('node:net');
  const rawFd = process.env.NACHO_TOOL_FD;
  delete process.env.NACHO_TOOL_FD;
  const fd = typeof rawFd === 'string' && /^[1-9][0-9]*$/.test(rawFd) ? Number(rawFd) : null;
  let socket = null;
  if (fd !== null) {
    socket = new Socket({ fd, readable: true, writable: true });
    socket.setEncoding('utf8');
    socket.unref();
  }
  const tools = boxedTools(socket);
  const script = new Function('exports', 'require', 'module', '__filename', '__dirname', 'tools', source);
  script.call(exports, exports, require, module, __filename, __dirname, tools);
}

function boxedTools(socket) {
  const failure = (code, summary) => ({ ok: false, code, summary });
  const pending = new Map();
  let seq = 0;
  let closed = false;
  let buffer = '';

  const failPending = (code, summary) => {
    closed = true;
    const err = failure(code, summary);
    for (const resolve of pending.values()) {
      resolve(err);
    }
    pending.clear();
  };

  if (socket) {
    socket.on('data', (chunk) => {
      buffer += chunk;
      for (;;) {
        const nl = buffer.indexOf('\n');
        if (nl === -1) break;
        const line = buffer.slice(0, nl).trim();
        buffer = buffer.slice(nl + 1);
        if (!line) continue;
        let msg;
        try {
          msg = JSON.parse(line);
        } catch {
          continue;
        }
        if (typeof msg?.id !== 'string') continue;
        if (msg.type !== undefined && msg.type !== 'tool_res') continue;
        const resolve = pending.get(msg.id);
        if (!resolve) continue;
        pending.delete(msg.id);
        if (pending.size === 0) socket.unref();
        if (msg.error !== undefined && msg.error !== null) {
          if (typeof msg.error === 'string') {
            resolve(failure('boxed_tool_error', msg.error));
          } else {
            resolve(failure(msg.error.code ?? msg.error.data?.code ?? 'boxed_tool_error', msg.error.message ?? 'Boxed tool error.'));
          }
        } else if (Object.hasOwn(msg, 'result') && msg.result !== undefined) {
          resolve(msg.result);
        } else {
          resolve(failure('boxed_tools_protocol', 'Boxed tools returned no result.'));
        }
      }
    });
    socket.on('error', () => failPending('sandbox_stream_closed', 'Boxed tools stream closed.'));
    socket.on('close', () => failPending('sandbox_stream_closed', 'Boxed tools stream closed.'));
    socket.on('end', () => failPending('sandbox_stream_closed', 'Boxed tools stream closed.'));
  }

  const MAX_IMAGE_FRAME_BYTES = 768 * 1024;
  const sendLine = (id, line) => new Promise((resolve) => {
    pending.set(id, resolve);
    socket.ref();
    try {
      socket.write(line);
    } catch {
      pending.delete(id);
      if (pending.size === 0) socket.unref();
      resolve(failure('sandbox_stream_closed', 'Boxed tools stream closed.'));
    }
  });

  const request = (method, params) => {
    if (!socket) return Promise.resolve(failure('boxed_tools_unavailable', 'Boxed tools are not configured for this run.'));
    if (closed) return Promise.resolve(failure('sandbox_stream_closed', 'Boxed tools stream closed.'));
    const id = String(++seq);
    const line = `${JSON.stringify({ type: 'tool_req', id, method, params })}\n`;
    return sendLine(id, line);
  };

  const returnImage = (input) => {
    if (!input || typeof input !== 'object' || Array.isArray(input)) {
      return Promise.resolve(failure('invalid_params', 'tools.returnImage expects { mime_type, data_base64, name }.'));
    }
    if (!socket) return Promise.resolve(failure('boxed_tools_unavailable', 'Boxed tools are not configured for this run.'));
    if (closed) return Promise.resolve(failure('sandbox_stream_closed', 'Boxed tools stream closed.'));
    const id = String(++seq);
    const line = `${JSON.stringify({ type: 'tool_req', id, method: 'images/return', params: input })}\n`;
    if (Buffer.byteLength(line, 'utf8') > MAX_IMAGE_FRAME_BYTES) {
      return Promise.resolve(failure('image_too_large', 'Encoded image request exceeds 768 KiB frame limit.'));
    }
    return sendLine(id, line);
  };

  const list = () => request('tools/list', {});
  const call = (name, args = {}) => request('tools/call', { name, arguments: args });
  const discovery = {
    call,
    returnImage,
    waitForRequest: async (id) => {
      for (;;) {
        const status = await request('requests/status', { id });
        if (status.state !== 'pending') return status;
        await new Promise(resolve => setTimeout(resolve, 1000));
      }
    },
    search: async (input = '') => {
      const query = input && typeof input === 'object' && !Array.isArray(input) ? input.query : input;
      if (typeof query !== 'string') {
        return failure('invalid_params', 'tools.search expects a query string or { query: string }.');
      }
      const result = await list();
      if (!result.tools) return result;
      const needle = query.toLowerCase();
      return result.tools.filter(({ name, description }) =>
        name.toLowerCase().includes(needle) || description.toLowerCase().includes(needle));
    },
    describe: async (input) => {
      const name = input && typeof input === 'object' && !Array.isArray(input) ? input.name : input;
      if (typeof name !== 'string' || !name.trim()) {
        return failure('invalid_params', 'tools.describe expects a non-empty tool name or { name: string }.');
      }
      const result = await list();
      if (!result.tools) return result;
      return result.tools.find((tool) => tool.name === name)
        ?? failure('tool_unavailable', `Tool ${name} is not available in this session.`);
    },
  };
  return new Proxy(Object.assign(Object.create(null), discovery), {
    get: (target, name) => {
      if (Object.hasOwn(target, name)) return target[name];
      if (typeof name !== 'string' || name === 'then') return undefined;
      return (args) => call(name, args);
    },
  });
}
