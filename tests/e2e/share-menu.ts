import { Page } from '@playwright/test';
import { closeSync, ftruncateSync, mkdtempSync, openSync, writeFileSync } from 'fs';
import { join } from 'path';
import { tmpdir } from 'os';

type FilePayload = { name: string; mimeType: string; buffer: Buffer };
type Share = { files?: string[] | FilePayload[]; title?: string; text?: string; url?: string };

// What Chrome does with the manifest's share_target: a multipart form POST
// to /share, files under "files" and the text parts under their own names
export async function shareFromMenu(page: Page, { files = [], ...fields }: Share) {
  await page.evaluate((fields) => {
    const form = document.createElement('form');
    form.id = 'share-menu';
    form.method = 'post';
    form.action = '/share';
    form.enctype = 'multipart/form-data';
    form.hidden = true;
    const input = document.createElement('input');
    input.type = 'file';
    input.name = 'files';
    input.multiple = true;
    form.append(input);
    for (const [name, value] of Object.entries(fields)) {
      const field = document.createElement('input');
      field.name = name;
      field.value = value as string;
      form.append(field);
    }
    document.body.append(form);
  }, fields);
  if (files.length) {
    await page.locator('#share-menu input[type=file]').setInputFiles(files);
  }
  await page.locator('#share-menu').evaluate((form: HTMLFormElement) => form.submit());
}

export async function openWithWorker(page: Page) {
  await page.goto('/');
  await page.waitForFunction(() => navigator.serviceWorker.controller !== null);
}

export function tempFile(name: string, contents: string | Buffer) {
  const path = join(mkdtempSync(join(tmpdir(), 'share-')), name);
  writeFileSync(path, contents);
  return path;
}

// All zeros and sparse, so no memory or disk goes on its size
export function sparseFile(name: string, size: number) {
  const path = join(mkdtempSync(join(tmpdir(), 'share-')), name);
  const fd = openSync(path, 'w');
  ftruncateSync(fd, size);
  closeSync(fd);
  return path;
}
