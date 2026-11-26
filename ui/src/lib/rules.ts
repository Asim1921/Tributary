import { mark, sayError, t } from './locale.svelte';
import type { AfterRule, RuleAction, RuleLogEntry } from './types';

/** The kinds of step a rule can take, in the order the editor offers them. */
export const ACTION_KINDS: { kind: RuleAction['kind']; label: string }[] = [
  { kind: 'rename', label: mark('Rename') },
  { kind: 'move', label: mark('Move to a folder') },
  { kind: 'unpack', label: mark('Unpack') },
  { kind: 'findChecksum', label: mark('Look for a published checksum and check it') },
  { kind: 'run', label: mark('Run a program') },
  { kind: 'convert', label: mark('Convert') },
];

export function actionLabel(kind: RuleAction['kind']): string {
  return t(ACTION_KINDS.find((item) => item.kind === kind)?.label ?? kind);
}

/** A new rule, matching everything and doing nothing yet. */
export function newRule(name: string): AfterRule {
  return {
    name,
    enabled: true,
    when: { categories: [], sites: [], extensions: [], minMb: null, maxMb: null, queue: null },
    then: [],
  };
}

/** A new step of a kind, with its fields ready to fill in. */
export function newAction(kind: RuleAction['kind']): RuleAction {
  switch (kind) {
    case 'rename':
      return { kind, pattern: '{date} {name}' };
    case 'move':
      return { kind, folder: '' };
    case 'run':
      return { kind, program: '', arguments: '"{file}"' };
    case 'convert':
      return { kind, preset: 'mp3', replace: false };
    default:
      return { kind };
  }
}

/** A list typed as `pdf, docx` or one per line, without blanks or repeats. */
export function parseList(text: string): string[] {
  const items: string[] = [];
  for (const piece of text.split(/[,;\n]/)) {
    const item = piece.trim();
    if (item && !items.some((known) => known.toLowerCase() === item.toLowerCase())) items.push(item);
  }
  return items;
}

/** A size typed in MB: a whole number, or nothing. */
export function parseMegabytes(text: string): number | null {
  const value = Number.parseInt(text.trim(), 10);
  return Number.isFinite(value) && value >= 0 ? value : null;
}

/** Whether a rule can't do anything as it stands, and why. */
export function ruleProblem(rule: AfterRule): string | null {
  if (rule.then.length === 0) return t('Add a step for this rule to take.');
  for (const action of rule.then) {
    if (action.kind === 'rename' && !action.pattern.trim()) return t('The new name is empty.');
    if (action.kind === 'move' && !action.folder.trim()) return t('Choose a folder to move to.');
    if (action.kind === 'run' && !action.program.trim()) return t('Choose a program to run.');
  }
  const { minMb, maxMb } = rule.when;
  if (minMb !== null && maxMb !== null && minMb > maxMb) {
    return t('The smallest size is larger than the largest.');
  }
  return null;
}

/** One line of a download's rule log, in the user's words. */
export function describeLogEntry(entry: RuleLogEntry): string {
  const what = actionLabel(entry.action);
  const rule = entry.rule.trim() || t('A rule');
  const detail = entry.detail ? sayError(entry.detail) : entry.ok ? t('done') : t('failed');
  return t('{rule}, {action}: {detail}', { rule, action: what, detail });
}
