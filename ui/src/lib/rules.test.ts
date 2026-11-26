import { describe, expect, it } from 'vitest';

import { describeLogEntry, newAction, newRule, parseList, parseMegabytes, ruleProblem } from './rules';

describe('rules after a download', () => {
  it('read lists however they are typed', () => {
    expect(parseList('pdf, docx;PDF\n .zip ,, ')).toEqual(['pdf', 'docx', '.zip']);
    expect(parseList('')).toEqual([]);
  });

  it('read sizes as whole megabytes or nothing', () => {
    expect(parseMegabytes(' 25 ')).toBe(25);
    expect(parseMegabytes('')).toBeNull();
    expect(parseMegabytes('lots')).toBeNull();
    expect(parseMegabytes('-3')).toBeNull();
  });

  it('say what is missing before a rule can work', () => {
    const rule = newRule('Sort');
    expect(ruleProblem(rule)).toMatch(/Add a step/);
    rule.then.push(newAction('move'));
    expect(ruleProblem(rule)).toMatch(/folder/);
    rule.then[0] = { kind: 'move', folder: 'D:/Sorted' };
    expect(ruleProblem(rule)).toBeNull();
    rule.when.minMb = 10;
    rule.when.maxMb = 5;
    expect(ruleProblem(rule)).toMatch(/smallest size/);
  });

  it('start new steps with useful values', () => {
    expect(newAction('rename')).toEqual({ kind: 'rename', pattern: '{date} {name}' });
    expect(newAction('run')).toEqual({ kind: 'run', program: '', arguments: '"{file}"' });
    expect(newAction('unpack')).toEqual({ kind: 'unpack' });
  });

  it('describe what each step did', () => {
    expect(describeLogEntry({ rule: 'Sort', action: 'rename', ok: true, detail: 'renamed to a.pdf' })).toBe(
      'Sort, Rename: renamed to a.pdf',
    );
    expect(describeLogEntry({ rule: '', action: 'move', ok: false, detail: null })).toBe(
      'A rule, Move to a folder: failed',
    );
  });
});
