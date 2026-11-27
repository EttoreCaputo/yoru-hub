<!--
  The guide's box (docs/assistant.md, Showing where to click): Yoru himself
  shows the place. The rest of the screen dims a little, a pearl ring
  breathes round the place, and beside it a pane of Liquid Glass holds
  Yoru, looking at the place and pointing at it, with the step. The glass
  is AppKit's, under this page (src-tauri/src/guide_box.rs): the page tells
  it where the pane is, and keeps the pane clear. Where macOS has no Liquid
  Glass the page draws a frosted pane of its own. The window takes no
  clicks, and it all goes when the user clicks in the ring.
-->
<script lang="ts">
  import { tick } from "svelte";
  import { fade } from "svelte/transition";
  import { call, on } from "./lib/api";
  import YoruBoard from "./lib/YoruBoard.svelte";

  type Drawn = { x: number; y: number; w: number; h: number; label: string };
  type Rect = { x: number; y: number; w: number; h: number; radius: number };

  let box = $state<Drawn | null>(null);
  // Bumped for each new box, so its entrance and Yoru's point start over.
  let key = $state(0);
  let reaction = $state<{ name: string; at: number } | null>(null);
  // The step's pane as laid out, for the glass under it and the dim round it.
  let paneEl = $state<HTMLDivElement | undefined>();
  let pane = $state<Rect | null>(null);
  // Whether AppKit draws the glass; until it says, the page doesn't either.
  let glass = $state(true);

  async function set(next: Drawn | null) {
    if (!next) {
      box = null;
      pane = null;
      return;
    }
    box = next;
    key += 1;
    pane = null;
    await tick();
    measure();
    // He points once he's there.
    setTimeout(() => (reaction = { name: "point", at: Date.now() }), 320);
  }

  function measure() {
    if (!paneEl) return;
    // Offsets, not the bounding box: they ignore the entrance's transform.
    pane = { x: paneEl.offsetLeft, y: paneEl.offsetTop, w: paneEl.offsetWidth, h: paneEl.offsetHeight, radius: Math.min(paneEl.offsetHeight / 2, 30) };
    void call<boolean>("guide_glass", { pane }).then(
      (drawn) => (glass = drawn),
      () => (glass = false),
    );
  }

  void call<Drawn | null>("guide_box").then(set);
  on<Drawn | null>("guide-box", set);

  /** Room round the place inside the ring. */
  const PAD = 6;
  /** From the ring to the pane. */
  const GAP = 18;
  /** Off the screen's edges. */
  const MARGIN = 12;
  /** Yoru's spot on the pane. */
  const YORU = 44;

  // The pane's width, guessed from the label so it can be placed before it's measured.
  const size = $derived.by(() => {
    const text = box?.label ?? "";
    const w = text ? Math.min(360, 14 + YORU + 10 + Math.min(text.length, 38) * 7.6 + 20) : YORU + 24;
    const lines = text ? Math.ceil((text.length * 7.6) / (w - YORU - 44)) : 1;
    return { w, h: Math.max(YORU + 20, 24 + lines * 20) };
  });

  // Right of the place, else left, else below, else above; always on screen.
  const spot = $derived.by(() => {
    if (!box) return null;
    const sw = window.innerWidth;
    const sh = window.innerHeight;
    const ring = { l: box.x - PAD, t: box.y - PAD, r: box.x + box.w + PAD, b: box.y + box.h + PAD };
    const clamp = (v: number, max: number) => Math.max(MARGIN, Math.min(v, max - MARGIN));
    const middleY = clamp((ring.t + ring.b) / 2 - size.h / 2, sh - size.h);
    const middleX = clamp((ring.l + ring.r) / 2 - size.w / 2, sw - size.w);
    // Beside it may slide up or down to stay on screen, above or below sideways.
    const tries = [
      { x: ring.r + GAP, y: middleY, side: "right" },
      { x: ring.l - GAP - size.w, y: middleY, side: "left" },
      { x: middleX, y: ring.b + GAP, side: "below" },
      { x: middleX, y: ring.t - GAP - size.h, side: "above" },
    ];
    const fits = (p: { x: number; y: number }) => p.x >= MARGIN && p.y >= MARGIN && p.x + size.w <= sw - MARGIN && p.y + size.h <= sh - MARGIN;
    const at = tries.find(fits) ?? tries[0];
    return { x: clamp(at.x, sw - size.w), y: clamp(at.y, sh - size.h), side: at.side };
  });

  // Yoru looks at the place, from his spot; mirrored when it's on his left,
  // since his pointing hand is the right one.
  const gaze = $derived.by(() => {
    if (!box || !spot) return null;
    const dx = box.x + box.w / 2 - (spot.x + 14 + YORU / 2);
    const dy = box.y + box.h / 2 - (spot.y + size.h / 2);
    const far = Math.max(1, Math.hypot(dx, dy));
    const mirrored = dx < 0;
    return { x: ((mirrored ? -dx : dx) / far) * 0.9, y: (dy / far) * 0.9, movedAt: key, mirrored };
  });
</script>

{#if box && spot}
  {#key key}
    <!-- The dim, with holes for the place and the pane: the glass mustn't be dimmed. -->
    <svg class="dim" width="100%" height="100%" aria-hidden="true" out:fade={{ duration: 200 }}>
      <defs>
        <mask id="holes">
          <rect width="100%" height="100%" fill="white" />
          <rect x={box.x - PAD} y={box.y - PAD} width={box.w + PAD * 2} height={box.h + PAD * 2} rx="12" fill="black" />
          {#if pane}<rect x={pane.x} y={pane.y} width={pane.w} height={pane.h} rx={pane.radius} fill="black" />{/if}
        </mask>
      </defs>
      <rect width="100%" height="100%" fill="rgba(10, 9, 14, 0.2)" mask="url(#holes)" />
    </svg>
    <div class="ring" out:fade={{ duration: 200 }} style:left="{box.x - PAD}px" style:top="{box.y - PAD}px" style:width="{box.w + PAD * 2}px" style:height="{box.h + PAD * 2}px">
      <i class="ripple" aria-hidden="true"></i>
    </div>
    <div
      class="pane"
      class:solid={!glass}
      bind:this={paneEl}
      out:fade={{ duration: 200 }}
      style:left="{spot.x}px"
      style:top="{spot.y}px"
      style:width="{size.w}px"
      style:min-height="{size.h}px"
      style:border-radius="{pane?.radius ?? size.h / 2}px"
    >
      <span class="yoru" class:mirrored={gaze?.mirrored}><span class="figure"><YoruBoard board="live" size={108} bare {gaze} {reaction} /></span></span>
      {#if box.label}<span class="label">{box.label}</span>{/if}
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
  .dim {
    position: fixed;
    inset: 0;
    pointer-events: none;
    animation: show 300ms ease-out both;
  }
  .ring {
    position: fixed;
    box-sizing: border-box;
    border-radius: 12px;
    border: 2px solid rgba(255, 255, 255, 0.95);
    /* The hairline keeps it seen on light windows, the glow on dark ones. */
    box-shadow:
      0 0 0 1px rgba(23, 21, 31, 0.55),
      0 0 18px 2px rgba(236, 233, 245, 0.5);
    animation:
      ring-in 420ms cubic-bezier(0.2, 0.9, 0.3, 1.15) both,
      breathe 2s ease-in-out 420ms infinite alternate;
    pointer-events: none;
  }
  .ripple {
    position: absolute;
    inset: -2px;
    border-radius: 13px;
    border: 1.5px solid rgba(255, 255, 255, 0.9);
    animation: ripple 2s ease-out 420ms infinite;
  }
  /* Clear: the glass is under it. Its content comes in with the glass's fade. */
  .pane {
    position: fixed;
    box-sizing: border-box;
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 10px 20px 10px 14px;
    color: #1d1d1f;
    pointer-events: none;
    animation: show 280ms ease-out 60ms both;
  }
  .pane.solid {
    background: rgba(246, 245, 250, 0.82);
    box-shadow:
      inset 0 0 0 0.5px rgba(255, 255, 255, 0.7),
      0 0 0 0.5px rgba(0, 0, 0, 0.12),
      0 10px 30px rgba(0, 0, 0, 0.18);
    backdrop-filter: blur(24px) saturate(1.6);
  }
  .yoru {
    flex: none;
    width: 44px;
    height: 44px;
    display: grid;
    place-items: center;
    animation: float 3.4s ease-in-out 600ms infinite;
  }
  .yoru.mirrored .figure {
    transform: scaleX(-1);
  }
  /* The figure is drawn on a disc much bigger than the sphere: centred, overflowing. */
  .figure {
    position: relative;
    display: block;
    width: 44px;
    height: 44px;
  }
  .figure > :global(*) {
    position: absolute;
    left: 50%;
    top: 50%;
    translate: -50% -50%;
  }
  .label {
    font:
      590 15px/20px var(--sans, -apple-system, BlinkMacSystemFont, sans-serif);
    letter-spacing: -0.012em;
    text-wrap: pretty;
  }
  @media (prefers-color-scheme: dark) {
    .pane {
      color: #f5f5f7;
    }
    .pane.solid {
      background: rgba(36, 34, 44, 0.78);
      box-shadow:
        inset 0 0 0 0.5px rgba(255, 255, 255, 0.14),
        0 10px 30px rgba(0, 0, 0, 0.35);
    }
  }
  @keyframes show {
    from {
      opacity: 0;
    }
  }
  @keyframes float {
    50% {
      transform: translateY(-2px);
    }
  }
  @keyframes ring-in {
    from {
      opacity: 0;
      transform: scale(1.3);
    }
  }
  @keyframes breathe {
    to {
      border-color: rgba(255, 255, 255, 0.65);
      box-shadow:
        0 0 0 1px rgba(23, 21, 31, 0.55),
        0 0 26px 6px rgba(236, 233, 245, 0.32);
    }
  }
  @keyframes ripple {
    from {
      opacity: 0.75;
      transform: scale(1);
    }
    to {
      opacity: 0;
      transform: scale(1.28);
    }
  }
</style>
