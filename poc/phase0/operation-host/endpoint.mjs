import { Worker, isMainThread, parentPort, workerData } from 'node:worker_threads';
import { manage } from './manager.mjs';

async function run(root, port) {
  try {
    await manage(root, message => port.send(message), callback => port.subscribe(callback));
  } catch (error) {
    port.send({ event: 'blocked', detail: String(error.message), code: error.code });
  }
}

if (!isMainThread) {
  await run(workerData, {
    send(message) {
      parentPort.postMessage(message);
      if (message.exit || message.event === 'blocked') parentPort.close();
    },
    subscribe: callback => parentPort.on('message', callback),
  });
} else if (process.argv[2] === '--operation-host') {
  await run(process.argv[3], {
    send(message) {
      process.send(message, () => {
        if (message.exit || message.event === 'blocked') process.disconnect();
      });
    },
    subscribe: callback => process.on('message', callback),
  });
} else if (process.argv[2] === '--gui') {
  if (process.argv[3] === 'A') {
    const worker = new Worker(new URL(import.meta.url), { workerData: process.argv[4] });
    process.on('message', message => worker.postMessage(message));
    worker.on('message', message => process.send(message));
    worker.on('exit', () => process.disconnect());
  } else {
    process.on('message', message => {
      if (message.action === 'metrics') {
        process.send({ request: message.request, result: {
          pid: process.pid, working_bytes: process.memoryUsage.rss(), cpu_us: process.cpuUsage(),
        } });
      } else if (message.shutdown) process.disconnect();
      else if (message.outbound) process.send({ forward: message.outbound });
      else process.send(message.inbound);
    });
    process.send({ event: 'gui-ready', pid: process.pid });
  }
}
