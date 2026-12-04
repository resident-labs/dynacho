const { spawn } = require('node:child_process');
const [dir, expiresAt, budget] = process.argv.slice(1);
const worker = spawn(process.execPath, ['-e', `
  const { randomBytes, createHash } = require('node:crypto');
  const { mkdirSync, rmdir } = require('node:fs');
  const { createServer } = require('node:net');
  const [dir, expiresAt, budget] = process.argv.slice(1);
  const remaining = Math.min(Number(expiresAt) - Date.now(), Number(budget));
  if (!(remaining > 0)) process.exit(1);
  process.umask(0o077);
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  const name = 'tools-' + randomBytes(6).toString('hex') + '.sock';
  const bearer = randomBytes(32).toString('hex');
  const server = createServer();
  server.once('connection', socket => {
    clearTimeout(expiry);
    server.close();
    socket.on('error', () => {});
    socket.end(bearer, () => socket.destroy());
  });
  const abandon = () => server.close(() => rmdir(dir, () => {}));
  const expiry = setTimeout(abandon, remaining);
  server.on('error', () => {
    clearTimeout(expiry);
    process.exitCode = 1;
  });
  process.stdout.on('error', () => {
    clearTimeout(expiry);
    if (server.listening) abandon();
  });
  server.listen(dir + '/' + name, () => {
    process.stdout.end(name + ' ' + createHash('sha256').update(bearer).digest('hex'));
  });
`, dir, expiresAt, budget], { detached: true, stdio: ['ignore', 'pipe', 'ignore'] });
worker.on('error', () => { process.exitCode = 1; });
worker.stdout.pipe(process.stdout);
worker.unref();
