<!--
  The guide's box (docs/assistant.md, Showing where to click): a pulsing box
  round the place Yoru points at, with its label, over the whole screen. The
  window takes no clicks; the app shows it and moves it to the right screen
  (src-tauri/src/guide_box.rs), and the box goes when the user clicks in it.
-->
<script lang="ts">
  import { call, on } from "./lib/api";

  type Drawn = { x: number; y: number; w: number; h: number; label: string };

  let box = $state<Drawn | null>(null);
  // Bumped for each new box, so its ping and fade start over.
  let key = $state(0);

  function set(next: Drawn | null) {
    if (next) {
      box = next;
      key += 1;
    } else {
      box = null;
    }
  }

  void call<Drawn | null>("guide_box").then(set);
  on<Drawn | null>("guide-box", set);

  // The label above the box, or below it near the top of the screen.
  const PAD = 6;
  const below = $derived(box ? box.y - PAD < 70 : false);
</script>

{#if box}
  {#key key}
    <div class="box" style:left="{box.x - PAD}px" style:top="{box.y - PAD}px" style:width="{box.w + PAD * 2}px" style:height="{box.h + PAD * 2}px">
      <i class="ping" aria-hidden="true"></i>
      {#if box.label}
        <span class="label" class:below>{box.label}</span>
      {/if}
    </div>
  {/key}
{/if}

<style>
  :global(html.guide),
  :global(html.guide body) {
    background: transparent;
    overflow: hidden;
    margin: 0;
  }
  .box {
    position: fixed;
    box-sizing: border-box;
    border-radius: 10px;
    border: 5px solid #ff6b00;
    background: rgba(255, 107, 0, 0.12);
    box-shadow:
      0 0 0 3px rgba(0, 0, 0, 0.55),
      0 0 18px 4px rgba(255, 107, 0, 0.8);
    animation:
      come 0.2s ease-out,
      breathe 1.4s ease-in-out infinite alternate;
    pointer-events: none;
  }
  .ping {
    position: absolute;
    inset: -5px;
    border-radius: 10px;
    border: 4px solid #ff6b00;
    animation: ping 1.4s ease-out infinite;
  }
  .label {
    position: absolute;
    left: -5px;
    bottom: calc(100% + 14px);
    max-width: 320px;
    width: max-content;
    padding: 9px 14px;
    border-radius: 10px;
    background: #ff6b00;
    color: #fff;
    font:
      600 16px/1.3 -apple-system,
      BlinkMacSystemFont,
      sans-serif;
    border: 1px solid rgba(0, 0, 0, 0.35);
    box-shadow: 0 2px 10px rgba(0, 0, 0, 0.35);
  }
  .label.below {
    bottom: auto;
    top: calc(100% + 14px);
  }
  @keyframes come {
    from {
      opacity: 0;
      transform: scale(1.08);
    }
  }
  @keyframes breathe {
    to {
      border-color: rgba(255, 107, 0, 0.6);
    }
  }
  @keyframes ping {
    from {
      opacity: 0.9;
      transform: scale(1);
    }
    to {
      opacity: 0;
      transform: scale(1.25);
    }
  }
</style>
