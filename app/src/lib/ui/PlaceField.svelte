<!--
  Where Claude runs on a cloud, beside its key: Amazon Bedrock's AWS region
  (us-east-1 by default) or Microsoft Foundry's resource (its name, or the
  deployment's whole Target URI). Saved, then the key is checked there.
-->
<script lang="ts">
  import { call, why } from "../api";
  import { i18n } from "../i18n/index.svelte";
  import type { Place } from "../types";

  let { provider, place, onchange }: { provider: "bedrock" | "azure"; place: Place | undefined; onchange?: () => void } = $props();
  const t = $derived(i18n.t.intelligence);
  let value = $state("");
  let busy = $state(false);
  let error = $state("");

  async function save(next: string | null) {
    busy = true;
    error = "";
    try {
      await call("set_service_place", { provider, place: next });
      value = "";
    } catch (e) {
      error = why(e);
    } finally {
      busy = false;
      onchange?.();
    }
  }
</script>

<div class="place">
  <div class="state">
    <span class="dot {place?.value ? 'done' : 'wait'}"></span>
    <span>
      <b>{t.place[provider]}</b>
      {#if place?.value}<code>{place.value}</code>{/if}
      <span class="dim">{place?.source === "env" ? t.fromEnv(place.env) : place?.source === "saved" ? t.saved : place?.value ? t.placeDefault : t.placeMissing}</span>
    </span>
  </div>
  <form class="row" onsubmit={(e) => (e.preventDefault(), save(value.trim()))}>
    <input bind:value placeholder={t.placeHint[provider]} autocomplete="off" spellcheck="false" aria-label={t.place[provider]} />
    <button class="btn primary" type="submit" disabled={!value.trim() || busy}>{busy ? i18n.t.settings.checking : t.placeSave}</button>
    {#if place?.source === "saved"}<button class="btn quiet" type="button" disabled={busy} onclick={() => save(null)}>{i18n.t.settings.removeKey}</button>{/if}
  </form>
  {#if error}<p class="error-text">{error}</p>{/if}
</div>

<style>
  .place {
    display: grid;
    gap: 10px;
  }
  .state {
    display: flex;
    align-items: center;
    gap: 8px;
    font-size: var(--fs-meta);
  }
  .state code {
    margin: 0 4px;
  }
  form {
    flex-wrap: nowrap;
  }
  input {
    flex: 1;
    min-width: 0;
  }
</style>
