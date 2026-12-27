import assert from 'node:assert/strict';
import { fork } from 'node:child_process';
import { once } from 'node:events';
import { mkdtemp, writeFile, readFile, access } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { performance } from 'node:perf_hooks';
import { identity, inspect } from './manager.mjs';

const endpoint = fileURLToPath(new URL('endpoint.mjs', import.meta.url));
const processes = new Set();
const emit = (event, evidence) => console.log(JSON.stringify({ event, ...evidence }));
let nextRequest = 0;

function launch(args) {
  const start = performance.now();
  const child = fork(endpoint, args, { stdio: ['ignore', 'ignore', 'inherit', 'ipc'], windowsHide: true });
  processes.add(child);
  const exit = once(child, 'exit').finally(() => processes.delete(child));
  const backlog = [];
  const pending = new Set();
  child.on('message', message => {
    const waiter = [...pending].find(entry => entry.match(message));
    if (waiter) waiter.resolve(message);
    else backlog.push(message);
  });
  function wait(match) {
    const index = backlog.findIndex(match);
    if (index !== -1) return Promise.resolve(backlog.splice(index, 1)[0]);
    return new Promise((resolve, reject) => {
      const finish = (callback, value) => {
        clearTimeout(timer);
        pending.delete(entry);
        callback(value);
      };
      const entry = { match, resolve: message => finish(resolve, message) };
      const timer = setTimeout(() => finish(reject, new Error('endpoint timeout')), 5000);
      pending.add(entry);
    });
  }
  return {
    child, exit, start, wait, outbound: message => child.send(message),
    event: (event, id) => wait(message => message.event === event && (id === undefined || id === message.id)),
    async request(action, payload = {}) {
      const request = ++nextRequest;
      child.send({ request, action, ...payload });
      const reply = await wait(message => message.request === request);
      if (reply.error) throw new Error(reply.error);
      return reply.result;
    },
    send(action, payload) {
      child.send({ request: ++nextRequest, action, ...payload });
    },
  };
}

function connect(gui, host) {
  const requests = new Map();
  gui.child.on('message', message => {
    if (!message.forward) return;
    requests.set(message.forward.request, message.forward.dropReply === true);
    host.outbound(message.forward);
  });
  const reply = message => {
    const drop = requests.get(message.request);
    if (requests.delete(message.request) && !drop && gui.child.connected) gui.outbound({ inbound: message });
  };
  host.child.on('message', reply);
  gui.child.on('exit', () => host.child.off('message', reply));
  return {
    async request(action, payload = {}) {
      const request = ++nextRequest;
      const reply = gui.wait(message => message.request === request);
      gui.outbound({ outbound: { request, action, ...payload } });
      const result = await reply;
      if (result.error) throw new Error(result.error);
      return result.result;
    },
    send(action, payload) {
      gui.outbound({ outbound: { request: ++nextRequest, action, ...payload } });
    },
  };
}

async function fixture(operation, pause) {
  const root = await mkdtemp(join(tmpdir(), 'fyler-phase0-'));
  const src = join(root, 'source.txt');
  await writeFile(src, 'phase0 fixture\n', { flag: 'wx' });
  const plan = { operation, source: 'source.txt', target: 'target.txt', expected: await identity(src) };
  return { root, job: { id: 'request-1', ...plan, approval: JSON.stringify(plan), pause } };
}

async function exists(path) {
  try {
    await access(path);
    return true;
  } catch (error) {
    if (error.code === 'ENOENT') return false;
    throw error;
  }
}

async function compare(candidate, scenario, attempt) {
  const pause = {
    copy: undefined, move: undefined, cancel: 'started', guiLoss: 'accepted',
    hostLoss: 'published', beforeReceipt: 'before-accept', lostReply: 'recorded',
    replaced: 'accepted',
  }[scenario];
  const { root, job } = await fixture(scenario === 'move' || scenario === 'hostLoss' ? 'move' : 'copy', pause);
  const gui = launch(['--gui', candidate, root]);
  const host = candidate === 'A' ? gui : launch(['--operation-host', root]);
  const ready = await host.event('ready');
  const startupMs = performance.now() - host.start;
  const resources = await host.request('metrics');
  const guiMetrics = candidate === 'C' ? await gui.request('metrics') : null;
  if (candidate === 'C') await gui.event('gui-ready');
  let client = candidate === 'A' ? host : connect(gui, host);
  let replacementGui;
  const privateStop = async endpoint => {
    assert(endpoint.child.kill());
    await endpoint.exit;
  };
  await assert.rejects(host.request('submit', { job }), /approval mismatch/);
  assert.deepEqual(await client.request('history'), []);
  await client.request('approve', { id: job.id, job });
  await assert.rejects(client.request('submit', { job: { ...job, dirty: true } }), /related dirty/);
  assert.equal(await client.request('status', { id: job.id }), null);
  const startedAt = performance.now();
  const receipt = pause ? host.event(pause, job.id) : null;
  let result;
  if (receipt) {
    client.send('submit', { job, dropReply: scenario === 'lostReply' });
    await receipt;
  } else {
    result = await client.request('submit', { job });
  }
  const observedMs = performance.now() - startedAt;
  const src = join(root, job.source);
  const dst = join(root, job.target);
  let state;
  const timings = {};
  let recovery;
  if (scenario === 'hostLoss' || (scenario === 'guiLoss' && candidate === 'A')) {
    await privateStop(host);
    const history = await inspect(root);
    state = history[0].state;
    assert.equal(state, scenario === 'hostLoss' ? 'started' : 'accepted');
    assert(await exists(src));
    assert.equal(await exists(dst), scenario === 'hostLoss');
    if (scenario === 'hostLoss') {
      const staged = join(root, job.id + '.part');
      const sourceMatchesApproval = await identity(src) === job.expected;
      const destinationMatchesStaging = await identity(dst) === await identity(staged);
      assert(sourceMatchesApproval && destinationMatchesStaging);
      recovery = { sourceMatchesApproval, destinationMatchesStaging, outcome: 'partial', retained: true };
    }
    const contender = launch(['--operation-host', root]);
    assert.equal((await contender.event('blocked')).code, 'EEXIST');
    await contender.exit;
  } else {
    if (scenario === 'guiLoss') {
      await privateStop(gui);
      assert.notEqual(host.child.exitCode, 0);
      replacementGui = launch(['--gui', candidate, root]);
      await replacementGui.event('gui-ready');
      client = connect(replacementGui, host);
      assert.equal((await client.request('status', { id: job.id })).state, 'accepted');
      assert.equal((await client.request('history')).length, 1);
    }
    if (scenario === 'move') {
      const contender = launch(['--operation-host', root]);
      assert.equal((await contender.event('blocked')).code, 'EEXIST');
      await contender.exit;
    }
    if (scenario === 'cancel') {
      await assert.rejects(host.request('shutdown'), /actual stop unconfirmed/);
      await assert.rejects(host.request('submit', { job: { ...job, id: 'request-2' } }), /busy/);
      const cancelAt = performance.now();
      await client.request('cancel');
      timings.cancel_ack_ms = performance.now() - cancelAt;
      await client.request('resume', { id: job.id });
      await host.event('recorded', job.id);
      timings.cancel_to_record_ms = performance.now() - cancelAt;
    } else if (receipt) {
      if (scenario === 'beforeReceipt') {
        assert.equal(await client.request('status', { id: job.id }), null);
        if (candidate === 'C') {
          await privateStop(gui);
          replacementGui = launch(['--gui', candidate, root]);
          await replacementGui.event('gui-ready');
          client = connect(replacementGui, host);
          assert.equal(await client.request('status', { id: job.id }), null);
          await client.request('cancel');
          await client.request('resume', { id: job.id });
          assert.equal(await client.request('status', { id: job.id }), null);
          await client.request('approve', { id: job.id, job });
          result = await client.request('submit', { job: { ...job, pause: undefined } });
        }
      }
      if (scenario === 'replaced') await writeFile(src, 'externally changed fixture\n');
      await client.request('resume', { id: job.id });
      if (scenario !== 'lostReply') await host.event('recorded', job.id);
    }
    const query = performance.now();
    const current = await client.request('status', { id: job.id });
    if (result) assert.deepEqual(result, current);
    result = current;
    timings.status_ms = performance.now() - query;
    state = result.state;
    assert.equal(state, scenario === 'cancel' ? 'cancelled' : scenario === 'replaced' ? 'rejected' : 'done');
    assert.equal(await exists(src), scenario !== 'move');
    if (state === 'done') assert.equal(await readFile(dst, 'utf8'), 'phase0 fixture\n');
    else assert(!(await exists(dst)));
    assert.equal((await client.request('history')).length, 1);
    assert.deepEqual(await client.request('submit', { job }), result);
    await assert.rejects(host.request('submit', { job: { ...job, expected: 'different' } }), /different plan/);
    await client.request('shutdown');
    await host.exit;
    assert(!(await exists(join(root, 'owner'))));
  }
  if (candidate === 'C' && scenario === 'hostLoss') await privateStop(gui);
  const survivingGui = replacementGui ?? gui;
  if (candidate === 'C' && survivingGui.child.connected) {
    survivingGui.outbound({ shutdown: true });
    assert.equal((await survivingGui.exit)[0], 0);
  }
  emit('trial', { candidate, scenario, attempt, state, startup_ms: startupMs, observed_ms: observedMs,
    ...timings, recovery, unapproved_rejected: true, dirty_rejected: true, manager_resources: resources, gui_resources: guiMetrics, sqlite: ready.sqlite, journal: await inspect(root), fixture: root.split(/[\\/]/).at(-1) });
}

async function corruptJournal(candidate) {
  const { root } = await fixture('copy');
  const journal = join(root, 'journal.sqlite');
  const original = Buffer.from('invalid journal fixture');
  await writeFile(journal, original, { flag: 'wx' });
  const endpoint = candidate === 'A'
    ? launch(['--gui', candidate, root])
    : launch(['--operation-host', root]);
  const result = await endpoint.event('blocked');
  await endpoint.exit;
  assert.deepEqual(await readFile(journal), original);
  assert.equal(await readFile(join(root, 'source.txt'), 'utf8'), 'phase0 fixture\n');
  assert(!(await exists(join(root, 'target.txt'))));
  assert(await exists(join(root, 'owner')));
  emit('corrupt_journal', { candidate, reason: result.detail, retained: true, mutation_started: false });
}

try {
  emit('environment', { node: process.version, platform: process.platform, architecture: process.arch });
  for (const scenario of ['copy', 'move', 'cancel', 'guiLoss', 'hostLoss', 'beforeReceipt', 'lostReply', 'replaced']) {
    for (let attempt = 1; attempt <= (scenario === 'copy' ? 5 : 1); attempt++) {
      for (const candidate of ['A', 'C']) await compare(candidate, scenario, attempt);
    }
  }
  for (const candidate of ['A', 'C']) await corruptJournal(candidate);
} finally {
  for (const child of processes) child.kill();
}
