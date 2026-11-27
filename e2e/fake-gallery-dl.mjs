// Stands in for gallery-dl in the end-to-end tests, so they need no network. It answers as
// gallery-dl 1.32's --resolve-json does, and is strict about the command line, because the
// real thing is only ever started the one way: settings files ignored, no questions, no
// cookies, and the page last, after `--`.
//
// The page address says what to answer:
//   ?gdl=error   gallery-dl's own report of a page it can't read
//   (otherwise)  three full-size pictures on the test server, each answering only when
//                asked with the gallery page as Referer, as image hosts do
//
// Every command line is logged, one JSON list a line, to FAKE_GALLERY_DL_LOG if set.

import { appendFileSync } from 'node:fs';

const args = process.argv.slice(2);
if (process.env.FAKE_GALLERY_DL_LOG) appendFileSync(process.env.FAKE_GALLERY_DL_LOG, `${JSON.stringify(args)}\n`);

const separator = args.indexOf('--');
const required = ['--config-ignore', '--no-input', '--resolve-json', '--range'];
const properly = required.every((option) => args.includes(option)) && separator === args.length - 2;
const leaky = args.some(
  (argument, index) =>
    index < separator &&
    (/cookie|--exec|--postprocessor/i.test(argument) || ['--config', '-c', '-C'].includes(argument)),
);

// Exit codes are set rather than exited with, so what was written is never cut short.
if (!properly || leaky) {
  process.stderr.write(`fake gallery-dl: refused ${JSON.stringify(args)}\n`);
  process.exitCode = 64;
} else {
  const page = new URL(args[args.length - 1]);
  if (page.searchParams.get('gdl') === 'error') {
    const failure = [[-1, { error: 'NotFoundError', message: 'Requested gallery could not be found' }]];
    process.stdout.write(JSON.stringify(failure, null, 2));
    process.exitCode = 4;
  } else {
    const referer = encodeURIComponent(`${page.origin}${page.pathname}`);
    const file = (size, name) => `${page.origin}/file/${size}.gdl?filename=${name}&require_referer=${referer}`;
    const answer = [
      [2, { category: 'fake', title: 'A gallery' }],
      [3, file('3K', 'full-one.jpg'), { filename: 'full-one', extension: 'jpg', num: 1 }],
      [3, file('4K', 'full-two.png'), { filename: 'full-two', extension: 'png', num: 2 }],
      [3, file('5K', 'full-three.webp'), { filename: 'full-three', extension: 'webp', num: 3 }],
      [3, 'ytdl:https://video.example/watch?v=1', { filename: 'skipped', extension: 'mp4' }],
    ];
    process.stdout.write(JSON.stringify(answer, null, 2));
  }
}
