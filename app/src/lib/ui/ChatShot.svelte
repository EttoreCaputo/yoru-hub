<!--
  A picture Yoru read the screen from (docs/assistant.md, The Mac): a
  thumbnail in the chat, full size on a click. The model got its text, not
  the picture; the file stays on the Mac in Yoru Hub's `shots/` folder, and
  the oldest go, so an old conversation may say it's gone.
-->
<script lang="ts">
  import { call } from "../api";
  import { i18n } from "../i18n/index.svelte";

  let { name }: { name: string } = $props();
  const t = $derived(i18n.t.conversation);

  let url = $state<string | null | undefined>(undefined);
  let big = $state(false);

  $effect(() => {
    url = undefined;
    void call<string | null>("chat_shot", { name }).then((u) => (url = u), () => (url = null));
  });

  function key(e: KeyboardEvent) {
    if (e.key === "Escape") big = false;
  }
</script>

<svelte:window onkeydown={big ? key : undefined} />

{#if url}
  <button class="thumb" onclick={() => (big = true)} title={t.shotOpen}>
    <img src={url} alt={t.shotAlt} />
  </button>
  {#if big}
    <button class="big" onclick={() => (big = false)} title={t.shotClose}>
      <img src={url} alt={t.shotAlt} />
    </button>
  {/if}
{:else if url === null}
  <span class="gone faint">{t.shotGone}</span>
{:else}
  <span class="thumb loading"></span>
{/if}

<style>
  .thumb {
    display: block;
    padding: 0;
    border: 1px solid var(--line, rgba(255, 255, 255, 0.12));
    border-radius: 10px;
    overflow: hidden;
    background: var(--ink-3);
    cursor: zoom-in;
    width: 220px;
    aspect-ratio: 16 / 10;
    transition: transform 160ms ease, border-color 160ms ease;
  }
  .thumb:hover {
    transform: translateY(-1px);
    border-color: var(--pearl-mid, #bdb8cf);
  }
  .thumb img {
    width: 100%;
    height: 100%;
    object-fit: cover;
    object-position: top left;
    display: block;
  }
  .loading {
    cursor: default;
    animation: wait 1.2s ease-in-out infinite;
  }
  .gone {
    font-size: var(--fs-meta);
  }
  .big {
    position: fixed;
    inset: 0;
    z-index: 100;
    display: grid;
    place-items: center;
    padding: 32px;
    border: 0;
    background: rgba(8, 7, 12, 0.82);
    backdrop-filter: blur(6px);
    cursor: zoom-out;
    animation: show 160ms ease-out;
  }
  .big img {
    max-width: 100%;
    max-height: 100%;
    border-radius: 12px;
    box-shadow: 0 20px 60px rgba(0, 0, 0, 0.5);
  }
  @keyframes wait {
    50% {
      opacity: 0.5;
    }
  }
  @keyframes show {
    from {
      opacity: 0;
    }
  }
</style>
