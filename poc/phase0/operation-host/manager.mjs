import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { open, readFile, lstat, link, unlink } from 'node:fs/promises';
import { join } from 'node:path';
import { DatabaseSync } from 'node:sqlite';

export async function identity(file) {
  const info = await lstat(file, { bigint: true });
  assert(info.isFile(), 'fixture requires regular files');
  const hash = createHash('sha256').update(await readFile(file)).digest('hex');
  return [info.dev, info.ino, info.size, info.mtimeNs, hash].map(String).join(':');
}

export async function inspect(root, readOnly = true) {
  const db = new DatabaseSync(join(root, 'journal.sqlite'), { readOnly });
  try {
    return db.prepare('SELECT id, plan, state, detail FROM jobs ORDER BY rowid').all();
  } finally {
    db.close();
  }
}

export async function manage(root, send, listen) {
  assert((await lstat(root)).isDirectory(), 'fixture root must be a directory');
  const marker = join(root, 'owner');
  const lock = await open(marker, 'wx');
  let db;
  try {
    await lock.writeFile(String(process.pid));
    await lock.sync();
    db = new DatabaseSync(join(root, 'journal.sqlite'));
    db.exec(`PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;
      CREATE TABLE IF NOT EXISTS jobs
        (id TEXT PRIMARY KEY, plan TEXT NOT NULL, state TEXT NOT NULL, detail TEXT);
    `);
  } catch (error) {
    await lock.close();
    throw error;
  }

  const lookup = db.prepare('SELECT * FROM jobs WHERE id = ?');
  const update = db.prepare('UPDATE jobs SET state = ?, detail = ? WHERE id = ?');
  const list = db.prepare('SELECT * FROM jobs ORDER BY rowid');
  const insert = db.prepare('INSERT INTO jobs VALUES (?, ?, ?, NULL)');
  const approvals = new Map();
  const held = new Map();
  let running = null;
  let closing = false;

  async function checkpoint(stage, job) {
    send({ event: stage, id: job.id });
    if (job.pause === stage) {
      await new Promise(resolve => held.set(job.id, resolve));
    }
  }

  async function submit(job) {
    const { id, operation, source, target, expected, approval } = job;
    assert(typeof id === 'string' && /^[a-z0-9-]+$/.test(id), 'bad request ID');
    assert(operation === 'move' || operation === 'copy');
    assert(source === 'source.txt' && target === 'target.txt', 'fixture paths only');
    const plan = JSON.stringify({ operation, source, target, expected });
    const existing = lookup.get(id);
    if (existing) {
      assert(existing.plan === plan, 'request ID reused with a different plan');
      return existing;
    }
    assert(!running && !list.all().some(row => ['accepted', 'started', 'unknown'].includes(row.state)),
      'busy or recovery required');
    assert(approvals.get(id) === approval && approval === plan && !job.dirty,
      'approval mismatch or related dirty buffer');
    approvals.delete(id);
    const token = { cancelled: false };
    running = token;
    try {
      if (job.pause === 'before-accept') await checkpoint('before-accept', job);
      if (token.cancelled) return { state: 'not-accepted' };
      insert.run(id, plan, 'accepted');
      await checkpoint('accepted', job);
      const src = join(root, source);
      const dst = join(root, target);
      const part = join(root, id + '.part');
      let sideEffectPossible = false;
      try {
        if (!token.cancelled) {
          assert.equal(await identity(src), expected, 'source changed after approval');
          update.run('started', null, id);
          await checkpoint('started', job);
        }
        if (token.cancelled) {
          update.run('cancelled', 'stopped before publication', id);
        } else {
          // The original is removed only after an exclusive publication and an identity check.
          // All paths are generated inside a dedicated, local fixture.
          const bytes = await readFile(src);
          assert.equal(createHash('sha256').update(bytes).digest('hex'), expected.split(':').at(-1));
          const transfer = await open(part, 'wx');
          sideEffectPossible = true;
          try {
            await transfer.writeFile(bytes);
            await transfer.sync();
          } finally {
            await transfer.close();
          }
          assert.equal(await identity(src), expected, 'source changed before publication');
          await link(part, dst);
          await checkpoint('published', job);
          assert.equal(await identity(part), await identity(dst));
          if (operation === 'move' && !token.cancelled) {
            assert.equal(await identity(src), expected, 'source changed before unlink');
            await unlink(src);
          }
          await unlink(part);
          const state = token.cancelled && operation === 'move' ? 'partial' : 'done';
          update.run(state, state === 'partial' ? 'target published, source retained' : null, id);
        }
      } catch (error) {
        update.run(sideEffectPossible ? 'unknown' : 'rejected', String(error.message), id);
      }
      await checkpoint('recorded', job);
      return lookup.get(id);
    } finally {
      running = null;
    }
  }

  listen(async ({ request, action, job, id }) => {
    try {
      assert(!closing, 'manager closing');
      let result;
      switch (action) {
        case 'approve':
          assert(!approvals.has(id), 'approval already registered');
          approvals.set(id, job.approval);
          result = true;
          break;
        case 'submit':
          result = await submit(job);
          break;
        case 'status':
          result = lookup.get(id) ?? null;
          break;
        case 'metrics':
          result = { pid: process.pid, working_bytes: process.memoryUsage.rss(), cpu_us: process.cpuUsage() };
          break;
        case 'history':
          result = list.all();
          break;
        case 'resume':
          held.get(id)?.();
          held.delete(id);
          result = true;
          break;
        case 'cancel':
          if (running) running.cancelled = true;
          result = Boolean(running);
          break;
        case 'shutdown':
          assert(!running, 'actual stop unconfirmed');
          closing = true;
          db.close();
          await lock.close();
          await unlink(marker);
          send({ request, result: true, exit: true });
          return;
        default:
          throw new Error('unknown action');
      }
      send({ request, result });
    } catch (error) {
      send({ request, error: String(error.message) });
    }
  });
  send({ event: 'ready', pid: process.pid, sqlite: db.prepare('SELECT sqlite_version() AS version').get().version });
}
