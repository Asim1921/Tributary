<script lang="ts">
  import { t } from '../lib/locale.svelte';

  import { pickFile, pickFolder } from '../lib/api';
  import { moveItem } from '../lib/toolbar';
  import {
    ACTION_KINDS,
    actionLabel,
    newAction,
    newRule,
    parseList,
    parseMegabytes,
    ruleProblem,
  } from '../lib/rules';
  import { PRESETS } from '../lib/convert';
  import type { AfterRule, Category, Queue, RuleAction } from '../lib/types';

  interface Props {
    rules: AfterRule[];
    categories: Category[];
    queues: Queue[];
  }

  let { rules = $bindable(), categories, queues }: Props = $props();

  /** The kind of step each rule's "Add a step" list has chosen. */
  let adding = $state<Record<number, RuleAction['kind']>>({});

  function addRule() {
    rules = [...rules, newRule(t('Rule {number}', { number: rules.length + 1 }))];
  }

  function moveRule(index: number, offset: -1 | 1) {
    rules = moveItem(rules, index, offset);
  }

  function removeRule(index: number) {
    rules = rules.filter((_, at) => at !== index);
  }

  function addStep(rule: AfterRule, index: number) {
    rule.then.push(newAction(adding[index] ?? 'rename'));
  }

  function moveStep(rule: AfterRule, index: number, offset: -1 | 1) {
    rule.then = moveItem(rule.then, index, offset);
  }

  async function browseFolder(action: RuleAction) {
    if (action.kind !== 'move') return;
    const picked = await pickFolder(action.folder || undefined);
    if (picked) action.folder = picked;
  }

  async function browseProgram(action: RuleAction) {
    if (action.kind !== 'run') return;
    const picked = await pickFile(t('Programs'), ['exe', 'bat', 'cmd', 'ps1']);
    if (picked) action.program = picked;
  }
</script>

<p class="note">
  {t('Each finished download goes through the rules in order, once it has been checked, joined and unpacked. A rule applies when everything given under When matches; parts left empty match anything. Its steps run in order, and one that fails stops the rest, leaving the file where it is.')}
</p>

<ol class="rules" id="options-rules">
  {#each rules as rule, index (index)}
    {@const problem = ruleProblem(rule)}
    <li class="rule" data-rule={rule.name}>
      <div class="head">
        <input type="checkbox" bind:checked={rule.enabled} aria-label={t('Use this rule')} />
        <input type="text" class="rule-name" bind:value={rule.name} aria-label={t('Rule name')} />
        <button type="button" disabled={index === 0} onclick={() => moveRule(index, -1)} aria-label={t('Move up')}>↑</button>
        <button type="button" disabled={index === rules.length - 1} onclick={() => moveRule(index, 1)} aria-label={t('Move down')}>↓</button>
        <button type="button" onclick={() => removeRule(index)}>{t('Delete')}</button>
      </div>

      <fieldset>
        <legend>{t('When')}</legend>
        <div class="grid">
          <label class="field">
            {t('Category')}
            <select
              value={rule.when.categories[0] ?? ''}
              onchange={(event) => {
                const chosen = event.currentTarget.value;
                rule.when.categories = chosen ? [chosen] : [];
              }}
            >
              <option value="">{t('Any')}</option>
              {#each categories as category (category.name)}
                <option value={category.name}>{t(category.name)}</option>
              {/each}
            </select>
          </label>
          <label class="field">
            {t('File types')}
            <input
              type="text"
              placeholder="pdf, docx"
              value={rule.when.extensions.join(', ')}
              onchange={(event) => (rule.when.extensions = parseList(event.currentTarget.value))}
            />
          </label>
          <label class="field">
            {t('Sites')}
            <input
              type="text"
              placeholder="*.example.com"
              value={rule.when.sites.join(', ')}
              onchange={(event) => (rule.when.sites = parseList(event.currentTarget.value))}
            />
          </label>
          <label class="field">
            {t('Queue')}
            <select
              value={rule.when.queue === null ? '' : String(rule.when.queue)}
              onchange={(event) => {
                const chosen = event.currentTarget.value;
                rule.when.queue = chosen ? Number(chosen) : null;
              }}
            >
              <option value="">{t('Any')}</option>
              {#each queues as queue (queue.id)}
                <option value={String(queue.id)}>{t(queue.name)}</option>
              {/each}
            </select>
          </label>
          <label class="field">
            {t('At least (MB)')}
            <input
              type="text"
              inputmode="numeric"
              value={rule.when.minMb ?? ''}
              onchange={(event) => (rule.when.minMb = parseMegabytes(event.currentTarget.value))}
            />
          </label>
          <label class="field">
            {t('At most (MB)')}
            <input
              type="text"
              inputmode="numeric"
              value={rule.when.maxMb ?? ''}
              onchange={(event) => (rule.when.maxMb = parseMegabytes(event.currentTarget.value))}
            />
          </label>
        </div>
      </fieldset>

      <fieldset>
        <legend>{t('Then')}</legend>
        <ol class="steps">
          {#each rule.then as action, stepIndex (stepIndex)}
            <li class="step" data-step={action.kind}>
              <span class="step-name">{actionLabel(action.kind)}</span>
              {#if action.kind === 'rename'}
                <input type="text" bind:value={action.pattern} aria-label={t('New name')} />
              {:else if action.kind === 'move'}
                <input type="text" bind:value={action.folder} aria-label={t('Folder to move to')} />
                <button type="button" onclick={() => browseFolder(action)}>{t('Browse…')}</button>
              {:else if action.kind === 'run'}
                <input type="text" bind:value={action.program} aria-label={t('Program')} placeholder={t('Program')} />
                <button type="button" onclick={() => browseProgram(action)}>{t('Browse…')}</button>
                <input type="text" class="wide" bind:value={action.arguments} aria-label={t('Arguments')} placeholder={t('Arguments')} />
              {:else if action.kind === 'convert'}
                <select bind:value={action.preset} aria-label={t('Convert to')}>
                  {#each PRESETS as preset (preset.id)}
                    <option value={preset.id}>{t(preset.label)}</option>
                  {/each}
                </select>
                <label class="check">
                  <input type="checkbox" bind:checked={action.replace} />
                  {t('Replace the original')}
                </label>
              {/if}
              <span class="step-buttons">
                <button type="button" disabled={stepIndex === 0} onclick={() => moveStep(rule, stepIndex, -1)} aria-label={t('Move up')}>↑</button>
                <button type="button" disabled={stepIndex === rule.then.length - 1} onclick={() => moveStep(rule, stepIndex, 1)} aria-label={t('Move down')}>↓</button>
                <button type="button" onclick={() => (rule.then = rule.then.filter((_, at) => at !== stepIndex))} aria-label={t('Remove step')}>×</button>
              </span>
            </li>
          {/each}
        </ol>
        <div class="add-step">
          <select
            aria-label={t('Step to add')}
            value={adding[index] ?? 'rename'}
            onchange={(event) => (adding[index] = event.currentTarget.value as RuleAction['kind'])}
          >
            {#each ACTION_KINDS as item (item.kind)}
              <option value={item.kind}>{t(item.label)}</option>
            {/each}
          </select>
          <button type="button" onclick={() => addStep(rule, index)}>{t('Add step')}</button>
        </div>
      </fieldset>
      {#if problem}<p class="error-text">{problem}</p>{/if}
    </li>
  {/each}
</ol>

<button type="button" id="options-add-rule" onclick={addRule}>{t('Add a rule')}</button>

<p class="note">
  {t('In a new name or folder: {name} is the name without its extension, {ext} the extension, {original} the whole name, {date} and {time} when it finished, {year}, {month}, {site} and {category}. A relative folder is inside the download’s own. A program’s arguments can use {file}, {folder}, {name} and {url}; quote them, as in "{file}".', {
    name: '{name}',
    ext: '{ext}',
    original: '{original}',
    date: '{date}',
    time: '{time}',
    year: '{year}',
    month: '{month}',
    site: '{site}',
    category: '{category}',
    file: '{file}',
    folder: '{folder}',
    url: '{url}',
  })}
</p>

<style>
  .rules {
    margin: 8px 0;
    padding: 0;
    list-style: none;
  }

  .rule {
    margin-bottom: 10px;
    padding: 8px;
    border: 1px solid var(--line);
    border-radius: 6px;
  }

  .head {
    display: flex;
    align-items: center;
    gap: 6px;
  }

  .rule-name {
    flex: 1;
    font-weight: 600;
  }

  fieldset {
    margin: 8px 0 0;
    padding: 4px 8px 8px;
    border: 1px solid var(--line);
    border-radius: 6px;
  }

  .grid {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 4px 12px;
  }

  .steps {
    margin: 0;
    padding: 0;
    list-style: none;
  }

  .step {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px;
    padding: 3px 0;
  }

  .step-name {
    min-width: 120px;
    font-size: 12px;
  }

  .step input {
    flex: 1;
    min-width: 120px;
  }

  .step input.wide {
    flex-basis: 100%;
  }

  .step-buttons {
    display: flex;
    gap: 2px;
    margin-inline-start: auto;
  }

  .add-step {
    display: flex;
    gap: 6px;
    margin-top: 4px;
  }
</style>
