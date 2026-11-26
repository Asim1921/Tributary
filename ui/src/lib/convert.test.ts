import { describe, expect, it } from 'vitest';

import { isMediaName, presetLabel } from './convert';

describe('converting', () => {
  it('is offered for video and sound files', () => {
    for (const name of ['a.mp4', 'b.MKV', 'c.webm', 'd.ts', 'e.flac', 'f.m4a']) expect(isMediaName(name), name).toBe(true);
    for (const name of ['a.zip', 'b.pdf', 'c.exe', null]) expect(isMediaName(name), String(name)).toBe(false);
  });

  it('names each preset', () => {
    expect(presetLabel('phone')).toBe('For phones');
  });
});
