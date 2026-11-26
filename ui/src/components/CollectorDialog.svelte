<script lang="ts">
  import { sayError, t } from '../lib/locale.svelte';
  import { onMount, untrack } from 'svelte';

  import * as api from '../lib/api';
  import {
    filterPackages,
    linkIds,
    linkName,
    offlineIds,
    packageSummary,
    startable,
    statusLabel,
  } from '../lib/collector';
  import { formatBytes } from '../lib/format';
  import type { CollectorAdded, LinkPackage, Queue } from '../lib/types';
  import Modal from './Modal.svelte';

  interface Props {
    defaultFolder: string;
    queues: Queue[];
    /** Called once links have gone into the download list. */
    onstarted: (count: number) => void;
    onclose: () => void;
  }

  let { defaultFolder, queues, onstarted, onclose }: Props = $props();

  let packages = $state<LinkPackage[]>([]);
  let chosen = $state(new Set<number>());
  /** Every link id seen so far, so new ones arrive chosen and old ones keep their choice. */
  let seen = new Set<number>();
  let pasted = $state('');
  let filter = $state('');
  let folder = $state(untrack(() => defaultFolder));
  let packageFolders = $state(true);
  let queueId = $state(1);
  let note = $state<string | null>(null);
  let problem = $state<string | null>(null);
  let renaming = $state<number | null>(null);
  let newName = $state('');

  const shown = $derived(filterPackages(packages, filter));
  const allIds = $derived(linkIds(packages));
  const chosenCount = $derived(allIds.filter((id) => chosen.has(id)).length);
  const toStart = $derived(startable(packages, chosen));
  const offline = $derived(offlineIds(packages));

  function receive(next: LinkPackage[]) {
    const fresh = linkIds(next).filter((id) => !seen.has(id));
    if (fresh.length > 0) {
      const nextChosen = new Set(chosen);
      for (const id of fresh) {
        seen.add(id);
        nextChosen.add(id);
      }
      chosen = nextChosen;
    }
    packages = next;
  }

  onMount(() => {
    let stop: (() => void) | undefined;
    let closed = false;
    void api.onCollector(receive).then((unlisten) => {
      if (closed) unlisten();
      else stop = unlisten;
    });
    api.collectorList().then(receive).catch(showProblem);
    return () => {
      closed = true;
      stop?.();
    };
  });

  function showProblem(error: unknown) {
    problem = sayError(error);
  }

  function describeAdded(added: CollectorAdded) {
    const parts = [t('{count, plural, one {# link added} other {# links added}}', { count: added.added })];
    if (added.repeated > 0) {
      parts.push(
        t('{count, plural, one {# was already here} other {# were already here}}', { count: added.repeated }),
      );
    }
    if (added.overLimit > 0) {
      parts.push(t('{count} left out, as the collector is full', { count: added.overLimit }));
    }
    note = parts.join(', ');
  }

  async function addPasted() {
    problem = null;
    try {
      describeAdded(await api.collectorAddText(pasted));
      pasted = '';
    } catch (error) {
      showProblem(error);
    }
  }

  async function addClipboard() {
    problem = null;
    try {
      describeAdded(await api.collectorAddClipboard());
    } catch (error) {
      showProblem(error);
    }
  }

  function toggle(id: number) {
    const next = new Set(chosen);
    if (!next.delete(id)) next.add(id);
    chosen = next;
  }

  function togglePackage(pkg: LinkPackage, on: boolean) {
    const next = new Set(chosen);
    for (const link of pkg.links) {
      if (on) next.add(link.id);
      else next.delete(link.id);
    }
    chosen = next;
  }

  function setShown(on: boolean) {
    const next = new Set(chosen);
    for (const id of linkIds(shown)) {
      if (on) next.add(id);
      else next.delete(id);
    }
    chosen = next;
  }

  const chosenIds = () => allIds.filter((id) => chosen.has(id));

  function run(action: Promise<unknown>) {
    problem = null;
    action.catch(showProblem);
  }

  function startRename(pkg: LinkPackage) {
    renaming = pkg.id;
    newName = pkg.name;
  }

  function finishRename(event: SubmitEvent) {
    event.preventDefault();
    if (renaming !== null) run(api.collectorRename(renaming, newName));
    renaming = null;
  }

  async function browse() {
    const picked = await api.pickFolder(folder);
    if (picked) folder = picked;
  }

  async function start(later: boolean) {
    problem = null;
    try {
      const count = await api.collectorStart(toStart, folder, packageFolders, later ? queueId : null, later);
      onstarted(count);
    } catch (error) {
      showProblem(error);
    }
  }
</script>

<Modal title={t('Link Collector')} wide {onclose}>
  <p class="note lede">
    {t('Paste or copy links, or send all the links on a page here. Each is checked before anything downloads, and parts of a split archive are put together. Public Google Drive, Dropbox, OneDrive and MediaFire links lead to their files.')}
  </p>

  <form class="paste" onsubmit={(event) => {
    event.preventDefault();
    void addPasted();
  }}>
    <textarea
      id="collector-text"
      rows="3"
      bind:value={pasted}
      placeholder={t('Paste links here, one or many, in any text')}
    ></textarea>
    <div class="paste-buttons">
      <button type="submit" disabled={!pasted.trim()}>{t('Add links')}</button>
      <button type="button" onclick={addClipboard}>{t('Add from clipboard')}</button>
    </div>
  </form>
  {#if note}<p class="note" id="collector-note">{note}</p>{/if}
  {#if problem}<p class="problem" role="alert">{problem}</p>{/if}

  <div class="actions">
    <input type="search" bind:value={filter} placeholder={t('Filter')} aria-label={t('Filter')} />
    <span class="note">{t('{chosen} of {count} chosen', { chosen: chosenCount, count: allIds.length })}</span>
    <span class="buttons">
      <button type="button" onclick={() => setShown(true)}>{t('Select all')}</button>
      <button type="button" onclick={() => setShown(false)}>{t('Select none')}</button>
      <button type="button" disabled={chosenCount === 0} onclick={() => run(api.collectorRecheck(chosenIds()))}>
        {t('Check again')}
      </button>
      <button type="button" disabled={chosenCount === 0} onclick={() => run(api.collectorRemove(chosenIds()))}>
        {t('Remove')}
      </button>
      <button type="button" disabled={offline.length === 0} onclick={() => run(api.collectorRemove(offline))}>
        {t('Remove offline')}
      </button>
      <button
        type="button"
        disabled={chosenCount === 0}
        onclick={() => run(api.collectorMove(chosenIds(), null, null))}
        title={t('Put the chosen links in a package of their own')}
      >
        {t('New package')}
      </button>
    </span>
  </div>

  <div class="packages" id="collector-packages">
    {#if packages.length === 0}
      <p class="empty note">{t('No links collected yet.')}</p>
    {/if}
    {#each shown as pkg (pkg.id)}
      {@const summary = packageSummary(pkg)}
      {@const all = pkg.links.every((link) => chosen.has(link.id))}
      <section class="package" data-package={pkg.name}>
        <header>
          <input
            type="checkbox"
            checked={all}
            aria-label={t('Choose the package {name}', { name: pkg.name })}
            onchange={(event) => togglePackage(pkg, event.currentTarget.checked)}
          />
          {#if renaming === pkg.id}
            <form class="rename" onsubmit={finishRename}>
              <!-- svelte-ignore a11y_autofocus -->
              <input type="text" bind:value={newName} autofocus aria-label={t('Package name')} />
              <button type="submit">{t('OK')}</button>
            </form>
          {:else}
            <button type="button" class="name link-button" onclick={() => startRename(pkg)} title={t('Rename')}>
              {pkg.name}
            </button>
          {/if}
          <span class="summary note">
            {t('{count, plural, one {# file} other {# files}}', { count: summary.count })}{#if summary.size > 0}, {summary.sizeKnown ? '' : '≥ '}{formatBytes(summary.size)}{/if}{#if summary.checking > 0}, {t('{count} being checked', { count: summary.checking })}{/if}
          </span>
        </header>
        <ul>
          {#each pkg.links as link (link.id)}
            <li class="status-{link.status}" data-url={link.url}>
              <label class="check" title={link.url}>
                <input type="checkbox" checked={chosen.has(link.id)} onchange={() => toggle(link.id)} />
                <span class="link-name">{linkName(link)}</span>
              </label>
              {#if link.site}<span class="site">{link.site}</span>{/if}
              {#if link.inList}<span class="site" title={t('This address is already in the download list')}>{t('In the list')}</span>{/if}
              {#if link.seenBefore && !link.inList}<span class="site" title={t('This file was downloaded before')}>{t('Downloaded before')}</span>{/if}
              <span class="size">{link.size === null ? '' : formatBytes(link.size)}</span>
              <span class="status" title={link.problem ?? ''}>{statusLabel(link)}</span>
            </li>
            {#if link.problem}
              <li class="reason note">{link.problem}</li>
            {/if}
          {/each}
        </ul>
      </section>
    {/each}
  </div>

  <div class="block">
    <label class="field" for="collector-folder">{t('Folder')}</label>
    <div class="folder-row">
      <input id="collector-folder" type="text" bind:value={folder} />
      <button type="button" onclick={browse}>{t('Browse…')}</button>
    </div>
    <label class="check own">
      <input id="collector-package-folders" type="checkbox" bind:checked={packageFolders} />
      {t('Put each package in a folder of its own name')}
    </label>
  </div>

  <label class="field">
    {t('Queue for later')}
    <select bind:value={queueId}>
      {#each queues as queue (queue.id)}
        <option value={queue.id}>{t(queue.name)}</option>
      {/each}
    </select>
  </label>

  {#snippet footer()}
    <button type="button" onclick={onclose}>{t('Close')}</button>
    <button type="button" disabled={toStart.length === 0} onclick={() => start(true)}>
      {t('Download later')}
    </button>
    <button type="button" class="primary" disabled={toStart.length === 0} onclick={() => start(false)}>
      {t('Start now')}
    </button>
  {/snippet}
</Modal>

<style>
  .lede {
    margin: 0 0 8px;
  }

  .paste textarea {
    width: 100%;
    box-sizing: border-box;
    resize: vertical;
    font: inherit;
  }

  .paste-buttons {
    display: flex;
    gap: 6px;
    margin: 4px 0 6px;
  }

  .problem {
    color: var(--danger, #c62828);
    margin: 4px 0;
  }

  .actions {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px;
    margin: 6px 0;
  }

  .actions input[type='search'] {
    width: 140px;
  }

  .buttons {
    display: flex;
    flex-wrap: wrap;
    gap: 4px;
    margin-inline-start: auto;
  }

  .packages {
    max-height: 300px;
    min-height: 80px;
    margin-bottom: 12px;
    padding: 4px 8px;
    overflow-y: auto;
    border: 1px solid var(--line);
    border-radius: 6px;
  }

  .empty {
    margin: 24px 0;
    text-align: center;
  }

  .package header {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 4px 0;
    border-bottom: 1px solid var(--line);
  }

  .package .name {
    font-weight: 600;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .link-button {
    padding: 0;
    color: inherit;
    background: none;
    border: none;
    cursor: text;
  }

  .rename {
    display: flex;
    gap: 4px;
  }

  .summary {
    margin-inline-start: auto;
    white-space: nowrap;
  }

  ul {
    margin: 2px 0 8px;
    padding: 0 0 0 20px;
    list-style: none;
  }

  li {
    display: flex;
    align-items: center;
    gap: 8px;
    min-height: 22px;
  }

  li .check {
    flex: 1;
    min-width: 0;
    margin: 0;
  }

  .link-name {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .site {
    flex: none;
    padding: 0 6px;
    font-size: 11px;
    border: 1px solid var(--line);
    border-radius: 8px;
  }

  .size {
    flex: none;
    min-width: 64px;
    text-align: end;
    font-variant-numeric: tabular-nums;
  }

  .status {
    flex: none;
    min-width: 76px;
    font-size: 12px;
  }

  .status-online .status {
    color: var(--ok, #2e7d32);
  }

  .status-offline .status,
  .status-offline .link-name {
    color: var(--danger, #c62828);
  }

  .reason {
    padding-inline-start: 26px;
    font-size: 12px;
  }

  .block {
    margin-bottom: 12px;
  }

  .block .field {
    margin-bottom: 4px;
  }

  .own {
    margin-top: 6px;
  }
</style>
