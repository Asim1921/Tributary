import { mark, t } from './locale.svelte';

export type Preset = 'mp4' | 'mp3' | 'phone' | 'smaller' | 'sound' | 'gif';

/** The presets, in the order they're offered, with what each is for. */
export const PRESETS: { id: Preset; label: string; note: string }[] = [
  { id: 'mp4', label: mark('MP4'), note: mark('Plays on every device and in every browser.') },
  { id: 'mp3', label: mark('MP3'), note: mark('The sound alone, for any music player.') },
  { id: 'phone', label: mark('For phones'), note: mark('No taller than 720 lines, and much smaller.') },
  { id: 'smaller', label: mark('Smaller'), note: mark('Looks the same in fewer bytes, but takes longer.') },
  { id: 'sound', label: mark('Sound alone (M4A)'), note: mark('The sound alone, in good quality.') },
  { id: 'gif', label: mark('GIF'), note: mark('A short moving picture with no sound, of the part chosen.') },
];

export function presetLabel(id: Preset): string {
  return t(PRESETS.find((preset) => preset.id === id)?.label ?? id);
}

/** Whether a file looks like something ffmpeg can convert, going by its name. */
export function isMediaName(name: string | null | undefined): boolean {
  return /\.(mp4|m4v|mkv|webm|mov|avi|wmv|flv|ts|mts|m2ts|3gp|mp3|m4a|aac|wav|flac|ogg|opus|wma|mpg|mpeg)$/i.test(
    name ?? '',
  );
}
