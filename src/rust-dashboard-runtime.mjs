// SPDX-License-Identifier: MIT

import { execFile, spawn } from 'node:child_process';
import { openSync, closeSync } from 'node:fs';
import { access, lstat, open, readFile, rename, stat, unlink, writeFile } from 'node:fs/promises';
import { createConnection } from 'node:net';
import { isAbsolute, join, dirname } from 'node:path';
import { promisify } from 'node:util';
import { setTimeout as sleep } from 'node:timers/promises';
import { randomUUID } from 'node:crypto';

import { checkConfig, resolveFrom } from './config-check.mjs';
import { layouts } from './dashboard-layout.mjs';

const run = promisify(execFile);
const local = (file, args) => run(file, args, { timeout: 10000, maxBuffer: 524288 });
const taskName = /^[a-z0-9][a-z0-9.-]*$/iu;
const validPort = port => Number.isInteger(port) && port >= 1024 && port <= 65535;
const isPath = value => typeof value === 'string' && isAbsolute(value);
const readJson = name => readFile(name, 'utf8').then(JSON.parse);

async function waitFor(check, message, timeout = 16000) {
  const deadline = Date.now() + timeout;
  do {
    const value = await check();
    if (value) return value;
    await sleep(250);
  } while (Date.now() < deadline);
  throw Error(message);
}

async function listening(port) {
  try {
    await local('/usr/sbin/lsof', ['-nP', `-iTCP:${port}`, '-sTCP:LISTEN']);
    return true;
  } catch (error) {
    if (error.code === 1 && !error.stderr) return false;
    throw error;
  }
}

async function lastRouteStatus(file) {
  let handle;
  try {
    handle = await open(file, 'r');
    const { size } = await handle.stat();
    const tail = Buffer.alloc(Math.min(size, 32768));
    const { bytesRead } = await handle.read(tail, 0, tail.length, size - tail.length);
    for (const line of tail.subarray(0, bytesRead).toString('utf8').trimEnd().split('\n').reverse()) {
      try {
        const value = JSON.parse(line);
        if (value.event === 'status' && value.component === 'router') {
          const age = Date.now() - Date.parse(value.observedAt);
          return age >= 0 && age < 4600 ? value : null;
        }
      } catch { /* A partial or unrelated log line carries no runtime status. */ }
    }
    return null;
  } catch (error) {
    if (error.code === 'ENOENT') return null;
    throw error;
  } finally {
    await handle?.close();
  }
}

async function removeStaleSocket(path) {
  const before = await lstat(path).catch(error => {
    if (error.code === 'ENOENT') return null;
    throw error;
  });
  if (!before) return;
  if (!before.isSocket() || before.uid !== process.getuid()) throw Error('Rust 路由路径已被其他文件占用。');
  await new Promise((resolve, reject) => {
    const sock = createConnection(path);
    sock.setTimeout(500);
    sock.once('connect', () => { sock.destroy(); reject(Error('此套接字已有 Rust 路由实例。')); });
    sock.once('timeout', () => { sock.destroy(); reject(Error('无法确认 Rust 路由已退出。')); });
    sock.once('error', error => { if (error.code === 'ECONNREFUSED') resolve(); else reject(error); });
  });
  const after = await lstat(path);
  if (before.ino !== after.ino || before.dev !== after.dev) throw Error('Rust 路由在检查期间重新启动。');
  await unlink(path);
}

export async function createRustRuntime(config) {
  const { stateDirectory: state, sourceConfig, inputApp, gestureApp, coordinatorScript,
    windowsHost, windowsTasks: tasks, inputCertificates: cert, inputPort, windowsInputPort,
    windowsControlPort, windowsUploadPort, windowsMacUploadPort } = config;
  if (![state, sourceConfig, inputApp, coordinatorScript,
    cert?.certificate, cert?.key, cert?.peer].every(isPath)) throw Error('Rust 控制台需要绝对路径的运行目录、程序和证书配置。');
  if (gestureApp !== undefined && !isPath(gestureApp)) throw Error('请使用绝对路径配置独立的 Mac 拖放助手。');
  if (typeof windowsHost !== 'string' || !/^[a-z0-9][a-z0-9.-]*$/iu.test(windowsHost) ||
      ![tasks?.input, tasks?.gesture].every(name => typeof name === 'string' && taskName.test(name)) ||
      tasks.input.toLowerCase() === tasks.gesture.toLowerCase()) {
    throw Error('请配置已信任的 Windows SSH 主机和两项不同的 Rust 计划任务。');
  }
  const runtime = await stat(state);
  if (!runtime.isDirectory() || runtime.uid !== process.getuid() || (runtime.mode & 0o077) !== 0) {
    throw Error('请为 Rust 版使用归当前用户所有的私有运行目录（0700）。');
  }
  const source = await readJson(sourceConfig);
  await checkConfig(sourceConfig);
  const route = resolveFrom(dirname(sourceConfig), source.routeSocket);
  if (source.routeBackend !== 'rust' || source.role !== 'source' || source.realFiles !== true ||
      ![source.macName, source.target].every(name => typeof name === 'string' && /^[a-z0-9_.-]+$/iu.test(name)) ||
      source.macName === source.target || (source.peerHost ?? '127.0.0.1') !== '127.0.0.1' || dirname(route) !== state) {
    throw Error('Rust 源端必须使用此运行目录内的路由套接字和本机配对端口。');
  }
  const native = resolveFrom(dirname(sourceConfig), source.nativeIPC);
  const upload = await readJson(resolveFrom(dirname(sourceConfig), source.uploadReceiver));
  const peer = await readJson(resolveFrom(dirname(sourceConfig), source.uploadPeer));
  const peerUrl = new URL(peer.baseURL);
  const localPorts = [inputPort, source.peerPort, upload.port, Number(peerUrl.port)];
  const remotePorts = [windowsInputPort, windowsControlPort, windowsUploadPort, windowsMacUploadPort];
  if (!localPorts.every(validPort) || new Set(localPorts).size !== localPorts.length ||
      !remotePorts.every(validPort) || new Set(remotePorts).size !== remotePorts.length ||
      peerUrl.hostname !== '127.0.0.1' || (upload.bind ?? '127.0.0.1') !== '127.0.0.1' ||
      dirname(native) !== state) throw Error('Rust 两端接收端需要独立的环回端口和私有原生助手目录。');
  const layoutFile = join(state, 'rust-layout.json');
  const log = join(state, 'coordinator.log');
  const inputBinary = join(inputApp, 'Contents', 'MacOS', 'edgebridge-input');
  const helperBinary = gestureApp && join(gestureApp, 'Contents', 'MacOS', 'EdgeBridgeGestureLab');
  const sourceArgs = [coordinatorScript, sourceConfig];
  const node = isAbsolute(process.argv0) ? process.argv0 : process.execPath;
  const inputArgs = edge => [String(inputPort), edge, cert.certificate, cert.key, cert.peer,
    '--drag-route', route, source.macName, source.target, ...(helperBinary ? [] : ['--native-ipc', native])];
  const signatures = {
    input: new Set(['left', 'right'].map(edge => [inputBinary, ...inputArgs(edge)].join(' '))),
    ...(helperBinary ? { helper: new Set([helperBinary]) } : {}),
    coordinator: new Set([node, process.execPath].map(binary => [binary, ...sourceArgs].join(' '))),
  };
  const forwards = [
    `-L127.0.0.1:${inputPort}:127.0.0.1:${windowsInputPort}`,
    `-L127.0.0.1:${source.peerPort}:127.0.0.1:${windowsControlPort}`,
    `-L127.0.0.1:${peerUrl.port}:127.0.0.1:${windowsUploadPort}`,
    `-R127.0.0.1:${windowsMacUploadPort}:127.0.0.1:${upload.port}`,
  ];
  const sshOptions = ['-T', '-n', '-oBatchMode=yes', '-oConnectTimeout=4', '-oStrictHostKeyChecking=yes'];
  const powershell = script => local('/usr/bin/ssh', [...sshOptions, windowsHost,
    'powershell.exe -NoProfile -NonInteractive -EncodedCommand ' +
      Buffer.from(`$ErrorActionPreference='Stop'; $ProgressPreference='SilentlyContinue'; ${script}`, 'utf16le').toString('base64')]);
  const task = (action, name) => powershell(`${action}-ScheduledTask -TaskName '${name}'`);

  async function layout() {
    const value = await readJson(layoutFile).catch(error => {
      if (error.code === 'ENOENT') return { layout: config.layout ?? 'mac-left' };
      throw error;
    });
    if (!layouts.includes(value.layout)) throw Error('Rust 屏幕布局无效。');
    return value.layout;
  }

  async function saveLayout(next) {
    const temp = layoutFile + '.' + randomUUID() + '.tmp';
    await writeFile(temp, JSON.stringify({ layout: next }) + '\n', { flag: 'wx', mode: 0o600 });
    try { await rename(temp, layoutFile); }
    catch (error) { await unlink(temp).catch(() => {}); throw error; }
  }

  async function processes() {
    const { stdout } = await local('/bin/ps', ['-axww', '-o', 'pid=,uid=,args=']);
    const known = {};
    for (const line of stdout.split('\n')) {
      const match = line.match(/^\s*(\d+)\s+(\d+)\s+(.*)$/u);
      if (!match || Number(match[2]) !== process.getuid()) continue;
      const [, pid, , args] = match;
      for (const [role, commands] of Object.entries(signatures)) if (commands.has(args)) known[role] = Number(pid);
      const [binary, ...flags] = args.split(' ');
      if (['ssh', '/usr/bin/ssh'].includes(binary) && flags.at(-1) === windowsHost && flags.includes('-N') &&
          forwards.every(flag => flags.includes(flag)) && flags.filter(flag => /^-[LRD]/u.test(flag)).length === forwards.length) {
        known.tunnel = Number(pid);
      }
    }
    return known;
  }

  async function windowsStatus() {
    try {
      const { stdout } = await powershell(`
        $inputTask = Get-ScheduledTask -TaskName '${tasks.input}' -ErrorAction SilentlyContinue
        $gestureTask = Get-ScheduledTask -TaskName '${tasks.gesture}' -ErrorAction SilentlyContinue
        $ports = @(Get-NetTCPConnection -LocalAddress 127.0.0.1 -State Listen -LocalPort ${remotePorts.slice(0, 3).join(',')} -ErrorAction SilentlyContinue).LocalPort
        @{
          available = [bool]$inputTask -and [bool]$gestureTask
          input = ($inputTask.State -eq 'Running')
          gesture = ($gestureTask.State -eq 'Running')
          portsOpen = [bool]$ports
          ready = ($inputTask.State -eq 'Running' -and $gestureTask.State -eq 'Running' -and
                   $ports -contains ${windowsInputPort} -and $ports -contains ${windowsControlPort} -and $ports -contains ${windowsUploadPort})
        } | ConvertTo-Json -Compress
      `);
      return JSON.parse(stdout.trim());
    } catch { return null; }
  }

  async function status() {
    const [known, remote, saved, snapshot] = await Promise.all([processes(), windowsStatus(), layout(), lastRouteStatus(log)]);
    const live = known.input && known.coordinator && snapshot?.inputPid === known.input && snapshot.coordinatorPid === known.coordinator
      ? snapshot : null;
    const keyboard = Boolean(known.tunnel && live?.inputConnected);
    const helper = helperBinary ? known.helper : known.input;
    const mac = Boolean(helper && live?.helperPid === helper && live.destinationAvailable);
    const drag = Boolean(keyboard && mac && remote?.ready);
    const present = Boolean(Object.keys(known).length || remote?.input || remote?.gesture || remote?.portsOpen);
    return {
      backend: 'rust', mode: drag ? 'running' : present ? 'partial' : remote ? 'stopped' : 'unknown',
      drag, keyboard, clipboard: keyboard && live?.clipboardConnected === true,
      mac, windows: remote?.ready ?? null, tunnel: Boolean(known.tunnel),
      layout: saved, layoutAvailable: true,
    };
  }

  async function stopLocal(role, pid) {
    if (!pid || (await processes())[role] !== pid) return;
    try { process.kill(pid, 'SIGTERM'); }
    catch (error) { if (error.code !== 'ESRCH') throw error; }
    await waitFor(async () => (await processes())[role] !== pid, 'Mac 上的 Rust 组件未退出。', 6000);
  }

  async function stopComponents() {
    const errors = [];
    const attempt = async operation => { try { await operation(); } catch (error) { errors.push(error.message); } };
    const known = await processes();
    for (const role of ['coordinator', 'helper', 'input', 'tunnel']) {
      await attempt(() => stopLocal(role, known[role]));
    }
    const remote = await windowsStatus();
    if (!remote) errors.push('暂未确认 Windows Rust 任务已停止。');
    if (remote?.input) await attempt(() => task('Stop', tasks.input));
    if (remote?.gesture) await attempt(() => task('Stop', tasks.gesture));
    if (remote?.input || remote?.gesture || remote?.portsOpen) await attempt(() => waitFor(async () => {
      const current = await windowsStatus();
      return current && !current.input && !current.gesture && !current.portsOpen;
    }, 'Windows Rust 任务仍在运行或端口尚未释放。'));
    if (errors.length) throw Error(errors.join(' '));
  }

  async function assertIdle() {
    const [known, current] = await Promise.all([processes(), lastRouteStatus(log)]);
    if (known.input === current?.inputPid && current?.inputConnected &&
        (current.inputIdle !== true || current.gestureActive !== false)) {
      throw Error('请结束拖放、松开键鼠，并把指针留在 Mac 后操作。');
    }
  }

  async function checkPermissions() {
    const programs = [
      [inputApp, '--check-input', 'accessibility=true input-monitoring=true', 'EdgeBridge Rust 的辅助功能和输入监控'],
    ];
    if (gestureApp) programs.push([gestureApp, '--check-accessibility', 'Accessibility: authorized', '原生拖放助手的辅助功能']);
    for (const [app, arg, expected, label] of programs) {
      const output = join(state, '.access-' + randomUUID());
      await writeFile(output, '', { flag: 'wx', mode: 0o600 });
      try {
        const launch = await local('/usr/bin/open', ['-g', '-n', '-W', '--stdout', output, '-a', app, '--args', arg])
          .then(() => null, error => error);
        if (launch && !launch.stderr?.includes('Unable to block on application')) throw launch;
        if (!(await readFile(output, 'utf8')).includes(expected)) throw Error(`请在 Mac 的隐私与安全性中开启${label}。`);
      } finally { await unlink(output).catch(() => {}); }
    }
  }

  async function start() {
    const current = await status();
    if (current.mode === 'running') return;
    if (await listening(24800)) throw Error('当前 Deskflow 键鼠服务正在运行。请先从原控制台停止，再启动 Rust 版。');
    if (current.mode === 'unknown') throw Error('暂时连不上 Windows。');
    const remote = await windowsStatus();
    if (!remote?.available) throw Error('Windows 上还缺少配置中的 Rust 键鼠或拖放任务。');
    const artifacts = [inputBinary, coordinatorScript, cert.certificate, cert.key, cert.peer];
    if (helperBinary) artifacts.push(helperBinary);
    await Promise.all(artifacts.map(file => access(file)));
    await checkPermissions();
    if (current.mode === 'partial') { await assertIdle(); await stopComponents(); }
    await removeStaleSocket(route);
    const edge = await layout() === 'mac-left' ? 'right' : 'left';
    try {
      await task('Start', tasks.input);
      await task('Start', tasks.gesture);
      await waitFor(async () => (await windowsStatus())?.ready, 'Windows Rust 组件尚未就绪，请检查登录桌面和计划任务。');
      await local('/usr/bin/ssh', ['-f', ...sshOptions, '-N', '-oExitOnForwardFailure=yes',
        '-oServerAliveInterval=5', '-oServerAliveCountMax=2', ...forwards, windowsHost]);
      await local('/usr/bin/open', ['-g', '-n', '--stdout', join(state, 'input.log'), '--stderr', join(state, 'input.err'),
        '-a', inputApp, '--args', ...inputArgs(edge)]);
      await waitFor(async () => {
        if (!(await processes()).input) return false;
        return await lstat(route).then(s => s.isSocket(), () => false);
      }, 'Rust 路由尚未启动，请检查输入配对证书与权限。');
      const fd = openSync(log, 'a', 0o600);
      try {
        const child = spawn(node, sourceArgs, { detached: true, stdio: ['ignore', fd, fd],
          env: { ...process.env, EDGEBRIDGE_MAC_EDGE: edge } });
        await new Promise((resolve, reject) => { child.once('spawn', resolve); child.once('error', reject); });
        child.unref();
      } finally { closeSync(fd); }
      await waitFor(async () => {
        const h = await stat(join(native, 'heartbeat')).catch(() => null);
        return h && Date.now() - h.mtimeMs < 2500 && (await processes()).coordinator;
      }, 'Rust 拖放协调器尚未连接。');
      if (gestureApp) await local('/usr/bin/open', ['-g', '-n', gestureApp]);
      await waitFor(async () => (await status()).mode === 'running', 'Rust 键鼠或双向拖放未完全连通。');
    } catch (error) {
      try { await stopComponents(); } catch (cleanup) {
        throw Error(`${error.message} 清理未完成：${cleanup.message}`);
      }
      throw error;
    }
  }

  async function stop() {
    await assertIdle();
    await stopComponents();
  }

  async function setLayout(next) {
    if (!layouts.includes(next)) throw Error('无效的屏幕布局。');
    const previous = await layout();
    if (previous === next) return;
    const current = await status();
    if (!['running', 'stopped'].includes(current.mode)) throw Error('请先恢复或停止 Rust 协同，再切换布局。');
    const active = current.mode === 'running';
    if (active) await assertIdle();
    try {
      if (active) await stopComponents();
      await saveLayout(next);
      if (active) await start();
    } catch (error) {
      try {
        await saveLayout(previous);
        if (active) await start();
      } catch { throw Error('原屏幕布局未能自动恢复。'); }
      throw error;
    }
  }

  return { status, start, stop, setLayout };
}
