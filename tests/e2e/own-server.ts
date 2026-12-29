import { APIRequestContext, expect, test } from '@playwright/test';
import { spawn } from 'node:child_process';
import { mkdtempSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

let started = 0;

// A server of the test's own, for settings the shared one can't have: every
// other spec shares one server with the rate limits off. Ports are per worker,
// so engines and workers running side by side never collide.
export async function ownServer(env: Record<string, string>) {
  const port = 3100 + test.info().workerIndex * 100 + (started++ % 100);
  const root = join(__dirname, '..', '..');
  const server = spawn(process.env.SERVER_BIN ?? join(root, 'target', 'debug', 'dksend'), [], {
    cwd: root,
    stdio: 'ignore',
    env: {
      ...process.env,
      HOST: '127.0.0.1',
      PORT: String(port),
      DATA_DIR: mkdtempSync(join(tmpdir(), 'dksend-own-')),
      ...env,
    },
  });
  const base = `http://127.0.0.1:${port}`;
  await expect
    .poll(async () => (await fetch(`${base}/healthz`).catch(() => null))?.status, { timeout: 20_000 })
    .toBe(200);
  return { base, stop: () => server.kill() };
}

// Uploads until the server refuses one, so the page's own uploads meet the
// limit; returns the refusal
export async function emptyUploadBucket(request: APIRequestContext, base: string, headers = {}) {
  for (let i = 0; i < 500; i++) {
    const response = await request.put(`${base}/?name=filler.txt`, { data: 'x', headers });
    if (response.status() === 429) {
      return response;
    }
  }
  throw new Error('never rate limited');
}
