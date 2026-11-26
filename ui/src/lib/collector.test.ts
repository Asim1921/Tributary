import { describe, expect, it } from 'vitest';

import { filterPackages, linkIds, linkName, offlineIds, packageSummary, startable } from './collector';
import type { CollectedLink, LinkPackage } from './types';

function link(id: number, extra: Partial<CollectedLink> = {}): CollectedLink {
  return {
    id,
    url: `https://example.com/files/${id}.bin`,
    name: null,
    size: null,
    resumable: false,
    status: 'waiting',
    problem: null,
    site: null,
    inList: false,
    seenBefore: false,
    ...extra,
  };
}

const packages: LinkPackage[] = [
  {
    id: 100,
    name: 'Holiday',
    namedByApp: true,
    links: [
      link(1, { name: 'Holiday.part1.rar', size: 100, status: 'online' }),
      link(2, { name: 'Holiday.part2.rar', size: 50, status: 'online' }),
    ],
  },
  {
    id: 101,
    name: 'example.com',
    namedByApp: true,
    links: [link(3, { status: 'offline', problem: 'gone' }), link(4, { status: 'checking' })],
  },
];

describe('the Link Collector', () => {
  it('sums up each package', () => {
    expect(packageSummary(packages[0]!)).toEqual({
      count: 2,
      online: 2,
      offline: 0,
      checking: 0,
      size: 150,
      sizeKnown: true,
    });
    expect(packageSummary(packages[1]!)).toMatchObject({ offline: 1, checking: 1, sizeKnown: false });
  });

  it('names a link by its file once known, otherwise by its address', () => {
    expect(linkName(link(1, { name: 'film.mkv' }))).toBe('film.mkv');
    expect(linkName(link(7))).toBe('7.bin');
  });

  it('starts only chosen links not known to be gone', () => {
    expect(startable(packages, new Set([1, 3, 4]))).toEqual([1, 4]);
    expect(linkIds(packages)).toEqual([1, 2, 3, 4]);
    expect(offlineIds(packages)).toEqual([3]);
  });

  it('filters by address, name or package, keeping the packages', () => {
    expect(filterPackages(packages, 'part2').map((pkg) => pkg.links.map((item) => item.id))).toEqual([[2]]);
    expect(filterPackages(packages, 'HOLIDAY')[0]?.links).toHaveLength(2);
    expect(filterPackages(packages, '/3.bin').map((pkg) => pkg.id)).toEqual([101]);
    expect(filterPackages(packages, '  ')).toBe(packages);
  });
});
