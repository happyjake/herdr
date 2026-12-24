import { expect, test } from 'bun:test';
import { readFile } from 'node:fs/promises';

test('the socket API lists the named-file methods together', async () => {
  const page = await readFile(
    new URL('../../docs/next/website/src/content/docs/socket-api.mdx', import.meta.url),
    'utf8',
  );
  const paneMethods = page.split('\n').find((line) => line.startsWith('| Pane |'));
  const methods = Array.from(paneMethods?.matchAll(/`(pane\.files|pane\.file\.[a-z.]+)`/g) ?? [], match => match[1]);
  expect(methods).toEqual([
    'pane.files', 'pane.file.open', 'pane.file.links', 'pane.file.stat', 'pane.file.chunk', 'pane.file.bytes', 'pane.file.info', 'pane.file.entries', 'pane.file.ticket', 'pane.file.ticket.drop',
    'pane.file.search', 'pane.file.related', 'pane.file.history',
  ]);
});
