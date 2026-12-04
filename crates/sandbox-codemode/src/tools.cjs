async function runBoxedScript(source) {
  const { createConnection } = require('node:net');
  const url = process.env.DYNA_BOXED_TOOLS_URL;
  const socketName = process.env.DYNA_BOXED_TOOLS_SOCKET;
  delete process.env.DYNA_BOXED_TOOLS_URL;
  delete process.env.DYNA_BOXED_TOOLS_SOCKET;
  const socket = createConnection(`${process.env.d}/${socketName}`);
  socket.setTimeout(1000, () => socket.destroy(new Error('Credential socket timed out.')));
  socket.setEncoding('utf8');
  let bearer = '';
  try {
    for await (const chunk of socket) {
      if (bearer.length + chunk.length > 64) throw new Error('Invalid credential.');
      bearer += chunk;
    }
    if (!/^[0-9a-f]{64}$/.test(bearer)) throw new Error('Invalid credential.');
  } catch {
    throw new Error('Could not consume the boxed tools credential.');
  }
  const tools = boxedTools(url, bearer);
  const script = new Function('exports', 'require', 'module', '__filename', '__dirname', 'tools', source);
  script.call(exports, exports, require, module, __filename, __dirname, tools);
}

function boxedTools(url, bearer) {
  const failure = (code, summary) => ({ ok: false, code, summary });
  const headers = { 'Content-Type': 'application/json', Authorization: `Bearer ${bearer}` };
  const send = globalThis.fetch;
  const request = async (method, params) => {
    if (!url || !bearer) return failure('boxed_tools_unavailable', 'Boxed tools are not configured for this run.');
    let reply;
    try {
      const response = await send(url, {
        method: 'POST', headers, redirect: 'error',
        body: JSON.stringify({ jsonrpc: '2.0', id: 1, method, params }),
      });
      if (!response.ok) {
        return failure('boxed_tools_http', `Boxed tools returned HTTP ${response.status}.`);
      }
      reply = await response.json();
    } catch {
      return failure('boxed_tools_transport', 'Could not exchange a response with the boxed tools endpoint.');
    }
    if (reply?.error) {
      return failure(reply.error.data?.code ?? 'boxed_tool_error', reply.error.message);
    }
    return reply?.result ?? failure('boxed_tools_protocol', 'Boxed tools returned no result.');
  };

  const list = () => request('tools/list', {});
  const call = (name, args = {}) => request('tools/call', { name, arguments: args });
  const discovery = {
    call,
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
