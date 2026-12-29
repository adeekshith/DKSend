import { APIRequestContext, Page, expect } from '@playwright/test';
import { copyFileSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, join } from 'node:path';

export const media = (file: string) => join(__dirname, 'fixtures', 'media', file);

const IMAGES = ['clip.png', 'clip.jpg', 'clip.gif', 'clip.webp', 'wide.png', 'tall.png', 'clip.avif'];

// A drop of `count` files on disk: images first, then a PDF and an MP3, then
// text files. Returns their paths.
export function batch(count: number, { images = 10, longNames = false } = {}): string[] {
  const dir = mkdtempSync(join(tmpdir(), 'dksend-batch-'));
  const stem = longNames ? 'holiday-photo-from-the-trip-with-a-name-far-too-long-to-fit-' : 'photo-';
  const paths: string[] = [];
  for (let i = 0; i < Math.min(images, count); i++) {
    const source = IMAGES[i % IMAGES.length];
    const path = join(dir, `${stem}${i + 1}.${source.split('.')[1]}`);
    copyFileSync(media(source), path);
    paths.push(path);
  }
  for (const [name, source] of [['report.pdf', 'doc.pdf'], ['voice.mp3', 'clip.mp3']]) {
    if (paths.length < count) {
      const path = join(dir, name);
      copyFileSync(media(source), path);
      paths.push(path);
    }
  }
  for (let i = 1; paths.length < count; i++) {
    const path = join(dir, `note-${i}.txt`);
    writeFileSync(path, `note number ${i}\n`);
    paths.push(path);
  }
  return paths;
}

export interface Created {
  code: string;
  page_url: string;
  zip_url: string;
  delete_url: string;
  delete_token: string;
}

// Shares the files as one collection through the API
export async function shareBatch(request: APIRequestContext, paths: string[], base = ''): Promise<Created> {
  const response = await request.post(`${base}/collections`);
  expect(response.status()).toBe(201);
  const created: Created = await response.json();
  for (const path of paths) {
    const name = encodeURIComponent(basename(path));
    const joined = await request.put(`${base}/?name=${name}&collection=${created.code}`, {
      data: readFileSync(path),
      headers: { 'X-Collection-Token': created.delete_token },
    });
    expect(joined.status()).toBe(201);
  }
  return created;
}

// Drops the files on the drop zone as a drag from the desktop would
export async function dropFiles(page: Page, paths: string[]) {
  const files = paths.map((path) => ({ name: basename(path), base64: readFileSync(path).toString('base64') }));
  const dataTransfer = await page.evaluateHandle((files) => {
    const transfer = new DataTransfer();
    for (const { name, base64 } of files) {
      const bytes = Uint8Array.from(atob(base64), (ch) => ch.charCodeAt(0));
      transfer.items.add(new File([bytes], name));
    }
    return transfer;
  }, files);
  await page.locator('#drop-zone').dispatchEvent('drop', { dataTransfer });
}

// Each entry's name and stored bytes, read through the central directory of a
// zip small enough to need no ZIP64 records
export function unzip(zip: Buffer): Map<string, Buffer> {
  const end = zip.length - 22;
  expect(zip.readUInt32LE(end), 'end of central directory').toBe(0x06054b50);
  const count = zip.readUInt16LE(end + 10);
  let at = zip.readUInt32LE(end + 16);
  const entries = new Map<string, Buffer>();
  for (let i = 0; i < count; i++) {
    expect(zip.readUInt32LE(at), `central header ${i}`).toBe(0x02014b50);
    expect(zip.readUInt16LE(at + 10), 'stored').toBe(0);
    const size = zip.readUInt32LE(at + 20);
    const nameLength = zip.readUInt16LE(at + 28);
    const local = zip.readUInt32LE(at + 42);
    const name = zip.toString('utf8', at + 46, at + 46 + nameLength);
    expect(zip.readUInt32LE(local), `local header of ${name}`).toBe(0x04034b50);
    const start = local + 30 + zip.readUInt16LE(local + 26) + zip.readUInt16LE(local + 28);
    entries.set(name, zip.subarray(start, start + size));
    at += 46 + nameLength + zip.readUInt16LE(at + 30) + zip.readUInt16LE(at + 32);
  }
  return entries;
}
