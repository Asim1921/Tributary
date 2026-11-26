<script lang="ts">
  import { sayError, t } from '../lib/locale.svelte';
  import { onMount } from 'svelte';

  import * as api from '../lib/api';
  import { PRESETS, type Preset } from '../lib/convert';
  import { parseClock, sectionProblem } from '../lib/video';
  import Modal from './Modal.svelte';

  interface Props {
    /** A download in the list, or a file chosen on disk. */
    download?: number;
    path?: string;
    name: string;
    onclose: () => void;
  }

  let { download, path, name, onclose }: Props = $props();

  let preset = $state<Preset>('mp4');
  let part = $state(false);
  let from = $state('0:00');
  let to = $state('0:10');
  let replace = $state(false);
  let job = $state<number | null>(null);
  let percent = $state(0);
  let output = $state<string | null>(null);
  let problem = $state<string | null>(null);

  const partProblem = $derived(part || preset === 'gif' ? sectionProblem(from, to, 0) : null);
  const busy = $derived(job !== null && output === null && problem === null);

  /** Ends heard before this dialog knew its job's number, as a short job's can be. */
  const ended = new Map<number, { output: string | null; problem: string | null }>();

  function finish(event: { output: string | null; problem: string | null }) {
    output = event.output;
    problem = event.problem;
    percent = 100;
  }

  onMount(() => {
    const stops = [
      api.onConvertProgress((event) => {
        if (event.job === job) percent = event.percent;
      }),
      api.onConvertFinished((event) => {
        if (event.job === job) finish(event);
        else ended.set(event.job, event);
      }),
    ];
    return () => stops.forEach((stop) => void stop.then((unlisten) => unlisten()));
  });

  async function start() {
    problem = null;
    output = null;
    percent = 0;
    const timed = part || preset === 'gif';
    try {
      job = await api.convertStart(
        download !== undefined ? { download } : { path },
        preset,
        timed ? parseClock(from) : null,
        timed ? parseClock(to) : null,
        replace && download !== undefined,
      );
      const early = ended.get(job);
      if (early) finish(early);
    } catch (error) {
      job = null;
      problem = sayError(error);
    }
  }

  function stop() {
    if (job !== null) void api.convertStop(job);
  }
</script>

<Modal title={t('Convert')} wide {onclose}>
  <p class="lede"><strong class="selectable">{name}</strong></p>

  <fieldset class="presets" disabled={busy}>
    <legend>{t('Convert to')}</legend>
    {#each PRESETS as item (item.id)}
      <label class="check preset">
        <input type="radio" name="preset" value={item.id} bind:group={preset} />
        <span><strong>{t(item.label)}</strong> <span class="note">{t(item.note)}</span></span>
      </label>
    {/each}
  </fieldset>

  <label class="check">
    <input type="checkbox" bind:checked={part} disabled={busy || preset === 'gif'} />
    {t('Only part of it')}
  </label>
  {#if part || preset === 'gif'}
    <div class="times">
      <label class="field">{t('From')}<input type="text" bind:value={from} disabled={busy} /></label>
      <label class="field">{t('To')}<input type="text" bind:value={to} disabled={busy} /></label>
    </div>
    {#if partProblem}<p class="error-text">{partProblem}</p>{/if}
  {/if}

  {#if download !== undefined}
    <label class="check">
      <input type="checkbox" bind:checked={replace} disabled={busy} />
      {t('Replace the original, so the list shows the new file')}
    </label>
  {/if}

  <p class="note">{t('The new file is saved beside the original. Converting video takes a while, and goes on if this is closed.')}</p>

  {#if job !== null}
    <progress id="convert-progress" max="100" value={percent}></progress>
  {/if}
  {#if output}
    <p class="done" id="convert-done" role="status">{t('Saved as {file}', { file: output })}</p>
  {/if}
  {#if problem}<p class="error-text" role="alert">{sayError(problem)}</p>{/if}

  {#snippet footer()}
    {#if busy}
      <button type="button" onclick={stop}>{t('Stop')}</button>
      <button type="button" class="primary" onclick={onclose}>{t('Close')}</button>
    {:else}
      <button type="button" onclick={onclose}>{t('Close')}</button>
      <button type="button" class="primary" id="convert-start" disabled={partProblem !== null} onclick={start}>
        {output ? t('Convert again') : t('Convert')}
      </button>
    {/if}
  {/snippet}
</Modal>

<style>
  .lede {
    margin: 0 0 8px;
    overflow-wrap: anywhere;
  }

  .presets {
    margin: 0 0 8px;
    padding: 4px 8px;
    border: 1px solid var(--line);
    border-radius: 6px;
  }

  .preset {
    align-items: flex-start;
    margin: 4px 0;
  }

  .times {
    display: flex;
    gap: 12px;
  }

  progress {
    width: 100%;
  }

  .done {
    overflow-wrap: anywhere;
  }
</style>
