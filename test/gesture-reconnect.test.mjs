// SPDX-License-Identifier: MIT
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { once } from 'node:events';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import readline from 'node:readline';
import { fileURLToPath } from 'node:url';
import { connectControl } from '../src/control-link.mjs';

test('a new authenticated router can restart its counters without admitting duplicates', {
  skip: process.platform === 'win32' ? 'POSIX pipe-only helper fixture' : false, timeout: 12000,
}, async t => {
  const dir = await fs.mkdtemp(path.join(os.tmpdir(), 'edgebridge-reconnect-'));
  t.after(() => fs.rm(dir, { recursive: true, force: true }));
  const key = path.join(dir, 'key.pem'), certificate = path.join(dir, 'cert.pem');
  execFileSync('openssl', ['req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1', '-subj', '/CN=reconnect-test',
    '-keyout', key, '-out', certificate], { stdio: 'ignore' });
  // Model the native helper's process-local sequence and generation guards.
  const nativeHelper = path.join(dir, 'helper.mjs');
  await fs.writeFile(nativeHelper, `#!/usr/bin/env node
import readline from 'node:readline';
let seq = 0, generation = 0;
for await (const line of readline.createInterface({ input: process.stdin })) {
  const m = JSON.parse(line);
  if (m.command === 'shutdown') break;
  if (m.command === 'prepare') {
    console.log(JSON.stringify({ event: 'prepared', id: m.id, generation: m.generation }));
    continue;
  }
  if (m.command !== 'candidate') continue;
  const stale = m.routeSeq <= seq || m.generation < generation;
  if (!stale) { seq = m.routeSeq; generation = m.generation; }
  console.log(JSON.stringify({ event: stale ? 'source-ignored' : 'source-ok', pid: process.pid }));
}
`, { mode: 0o700 });
  const token = randomUUID(), fixtureHash = createHash('sha256').update(await fs.readFile(nativeHelper)).digest('hex');
  const config = path.join(dir, 'test.json');
  await fs.writeFile(config, JSON.stringify({ role: 'destination', port: 0, token, key, certificate,
    nativeHelper, fixture: nativeHelper, fixtureHash }));
  const server = spawn(process.execPath, [fileURLToPath(new URL('../src/gesture-lab.mjs', import.meta.url)), config],
    { stdio: ['ignore', 'pipe', 'inherit'] });
  t.after(async () => {
    if (server.exitCode == null && server.signalCode == null) { server.kill(); await once(server, 'exit'); }
  });
  const lines = readline.createInterface({ input: server.stdout });
  const { port } = JSON.parse((await once(lines, 'line'))[0]);
  const peer = { host: '127.0.0.1', port, certificate: await fs.readFile(certificate), token };
  async function connect() {
    const link = await connectControl(peer);
    t.after(() => link.stream.destroy());
    return link;
  }
  async function request(link, message) {
    const reply = new Promise(resolve => {
      function handle(event) {
        if (event.event === 'heartbeat') return;
        link.off('message', handle); resolve(event);
      }
      link.on('message', handle);
    });
    await link.send(message);
    return reply;
  }
  const probe = (link, seq, generation) => request(link, { command: 'candidate', seq, generation });
  const prepare = (link, generation) => request(link, { command: 'prepare', id: randomUUID(), generation, fixtureHash });
  const first = await connect();
  const high = await probe(first, 100, 12);
  assert.equal(high.event, 'source-ok');
  await assert.rejects(connectControl({ ...peer, token: 'incorrect' }));
  await assert.rejects(connectControl(peer));
  assert.equal((await probe(first, 100, 12)).event, 'source-ignored');
  assert.equal((await probe(first, 101, 11)).event, 'source-ignored');
  // Disconnect before a prepared gesture receives its terminal event.
  assert.equal((await prepare(first, 12)).event, 'prepared');
  const closed = once(first, 'closed');
  first.stream.end();
  await closed;
  const second = await connect();
  const low = await probe(second, 1, 1);
  assert.equal(low.event, 'source-ok');
  assert.notEqual(low.pid, high.pid);
  assert.equal((await probe(second, 1, 1)).event, 'source-ignored');
  assert.equal((await prepare(second, 1)).event, 'prepared');
});
