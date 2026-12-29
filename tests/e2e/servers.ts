import { spawn } from 'child_process';
import { mkdtempSync } from 'fs';
import { join } from 'path';
import { tmpdir } from 'os';

export const TOKEN = 'e2e-upload-token';

export interface ExtraServer {
  base: string;
  stop: () => void;
}

// The shared webServer runs without UPLOAD_TOKEN and with the limiter off, so
// suites that need otherwise spawn their own instance, on a port per worker so
// that projects running side by side do not share it.
async function startServer(port: number, env: Record<string, string>): Promise<ExtraServer> {
  const base = `http://127.0.0.1:${port}`;
  const repoRoot = join(__dirname, '../..');
  const bin = process.env.SERVER_BIN || join(repoRoot, 'target/debug/dksend');
  const server = spawn(bin, [], {
    env: {
      ...process.env,
      HOST: '127.0.0.1',
      PORT: String(port),
      DATA_DIR: mkdtempSync(join(tmpdir(), 'dksend-e2e-')),
      ACCESS_LOG: '0',
      ...env,
    },
    // The server loads static/ relative to its working directory
    cwd: repoRoot,
    stdio: 'ignore',
  });
  for (let i = 0; i < 100; i++) {
    try {
      const response = await fetch(`${base}/healthz`);
      if (response.ok) return { base, stop: () => server.kill('SIGTERM') };
    } catch (_) {
      // not up yet
    }
    await new Promise((resolve) => setTimeout(resolve, 200));
  }
  server.kill('SIGTERM');
  throw new Error(`the server on port ${port} did not become ready`);
}

export const startTokenServer = (worker: number) => startServer(3100 + worker, { UPLOAD_TOKEN: TOKEN });

// 60 uploads a minute, so each Retry-After wait is a second
export const startRateLimitedServer = (worker: number) =>
  startServer(3200 + worker, { RATE_LIMIT_UPLOADS_PER_MIN: '60', RATE_LIMIT_LOOKUPS_PER_MIN: '0' });
