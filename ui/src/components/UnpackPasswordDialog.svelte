<script lang="ts">
  import { sayError, t } from '../lib/locale.svelte';
  import Modal from './Modal.svelte';

  interface Props {
    /** The archive's file name. */
    name: string;
    /** Why it's asking: no saved password fitted, or the one typed didn't. */
    problem: string | null;
    onsubmit: (password: string, remember: boolean) => void;
    onclose: () => void;
  }

  let { name, problem, onsubmit, onclose }: Props = $props();

  let password = $state('');
  let remember = $state(true);

  function submit(event: SubmitEvent) {
    event.preventDefault();
    if (password.trim()) onsubmit(password.trim(), remember);
  }
</script>

<Modal title={t('Archive password')} {onclose}>
  <form id="unpack-password" autocomplete="off" onsubmit={submit}>
    <p class="lede">
      {t('{name} is protected with a password. Sites that share such archives usually give it beside the link.', { name })}
    </p>
    {#if problem}<p class="note" role="status">{sayError(problem)}</p>{/if}
    <label class="field">
      {t('Password')}
      <!-- svelte-ignore a11y_autofocus -->
      <input type="text" bind:value={password} autocomplete="off" spellcheck="false" autofocus />
    </label>
    <label class="check">
      <input type="checkbox" bind:checked={remember} />
      {t('Add it to the saved passwords, to try on other archives')}
    </label>
  </form>

  {#snippet footer()}
    <button type="button" onclick={onclose}>{t('Not now')}</button>
    <button type="submit" form="unpack-password" class="primary" disabled={!password.trim()}>
      {t('Unpack')}
    </button>
  {/snippet}
</Modal>

<style>
  .lede {
    margin: 0 0 8px;
    overflow-wrap: anywhere;
  }
</style>
