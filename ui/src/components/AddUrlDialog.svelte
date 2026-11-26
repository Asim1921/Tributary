<script lang="ts">
  import { t } from '../lib/locale.svelte';
  import { isDownloadableUrl } from '../lib/format';
  import Modal from './Modal.svelte';

  interface Props {
    history: string[];
    onsubmit: (url: string) => void;
    /** Opens the Link Collector, for many links at once. */
    oncollector?: () => void;
    onclose: () => void;
  }

  let { history, onsubmit, oncollector, onclose }: Props = $props();

  let url = $state('');
  const valid = $derived(isDownloadableUrl(url));

  function submit(event: SubmitEvent) {
    event.preventDefault();
    if (valid) onsubmit(url.trim());
  }
</script>

<Modal title={t('Add URL')} {onclose}>
  <form id="add-url" autocomplete="off" onsubmit={submit}>
    <label class="field">
      {t('Address')}
      <!-- svelte-ignore a11y_autofocus -->
      <input
        type="url"
        list="url-history"
        bind:value={url}
        placeholder="https://"
        autocomplete="off"
        autofocus
      />
    </label>
    <datalist id="url-history">
      {#each history as item (item)}
        <option value={item}></option>
      {/each}
    </datalist>
    {#if url.trim() && !valid}
      <p class="note">{t('Enter a full address starting with http://, https://, ftp:// or magnet:')}</p>
    {/if}
  </form>

  {#snippet footer()}
    {#if oncollector}
      <button type="button" class="aside" onclick={oncollector}>{t('Many links…')}</button>
    {/if}
    <button type="button" onclick={onclose}>{t('Cancel')}</button>
    <button type="submit" form="add-url" class="primary" disabled={!valid}>{t('Continue')}</button>
  {/snippet}
</Modal>

<style>
  .aside {
    margin-inline-end: auto;
  }
</style>
