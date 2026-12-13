import { expect, test } from 'bun:test';
import { readFile } from 'node:fs/promises';

test('the socket API lists the named-file methods together', async () => {
  const page = await readFile(
    new URL('../../docs/next/website/src/content/docs/socket-api.mdx', import.meta.url),
    'utf8',
  );
  const paneMethods = page.split('\n').find((line) => line.startsWith('| Pane |'));
  for (const method of [
    'pane.files', 'pane.file.open', 'pane.file.chunk', 'pane.file.ticket', 'pane.file.ticket.drop',
  ]) {
    expect(paneMethods).toContain(`\`${method}\``);
  }
});
