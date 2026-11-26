import { mark, t } from './locale.svelte';
import { displayName } from './format';
import type { CollectedLink, LinkPackage } from './types';

/** A package's links, how many are ready, and their size so far. */
export function packageSummary(pkg: LinkPackage): {
  count: number;
  online: number;
  offline: number;
  checking: number;
  size: number;
  sizeKnown: boolean;
} {
  let online = 0;
  let offline = 0;
  let checking = 0;
  let size = 0;
  let sizeKnown = true;
  for (const link of pkg.links) {
    if (link.status === 'online') online += 1;
    else if (link.status === 'offline') offline += 1;
    else if (link.status === 'waiting' || link.status === 'checking') checking += 1;
    if (link.size === null) sizeKnown = false;
    else size += link.size;
  }
  return { count: pkg.links.length, online, offline, checking, size, sizeKnown };
}

const STATUS = {
  waiting: mark('Waiting'),
  checking: mark('Checking…'),
  online: mark('Online'),
  page: mark('Web page'),
  offline: mark('Offline'),
} as const;

/** The link's status in words. */
export function statusLabel(link: Pick<CollectedLink, 'status'>): string {
  return t(STATUS[link.status]);
}

/** The name to show for a link: its file's, once known, or the end of its address. */
export function linkName(link: Pick<CollectedLink, 'name' | 'url'>): string {
  return displayName({ fileName: link.name, url: link.url });
}

/** Every link's id in these packages. */
export function linkIds(packages: LinkPackage[]): number[] {
  return packages.flatMap((pkg) => pkg.links.map((link) => link.id));
}

/** The ids of the chosen links that can be downloaded: everything not known to be gone. */
export function startable(packages: LinkPackage[], chosen: Set<number>): number[] {
  return packages.flatMap((pkg) =>
    pkg.links.filter((link) => chosen.has(link.id) && link.status !== 'offline').map((link) => link.id),
  );
}

/** Links whose address or name contains the text, keeping the packages they're in. */
export function filterPackages(packages: LinkPackage[], text: string): LinkPackage[] {
  const wanted = text.trim().toLowerCase();
  if (!wanted) return packages;
  return packages
    .map((pkg) => ({
      ...pkg,
      links: pkg.name.toLowerCase().includes(wanted)
        ? pkg.links
        : pkg.links.filter(
            (link) =>
              link.url.toLowerCase().includes(wanted) || (link.name ?? '').toLowerCase().includes(wanted),
          ),
    }))
    .filter((pkg) => pkg.links.length > 0);
}

/** The ids of the offline links. */
export function offlineIds(packages: LinkPackage[]): number[] {
  return packages.flatMap((pkg) => pkg.links.filter((link) => link.status === 'offline').map((link) => link.id));
}
