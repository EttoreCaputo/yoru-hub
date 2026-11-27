<!--
  The guide's box (docs/assistant.md, Showing where to click): Yoru himself
  shows the place. The rest of the screen dims a little, a pearl ring
  breathes round the place, and next to it a black island like the notch
  holds Yoru, looking at it and pointing, with the step in white. The
  window takes no clicks; the app shows it and moves it to the right screen
  (src-tauri/src/guide_box.rs), and it all goes when the user clicks in the
  ring.
-->
<script lang="ts">
  import { fade } from "svelte/transition";
  import { call, on } from "./lib/api";
  import YoruBoard from "./lib/YoruBoard.svelte";

  type Drawn = { x: number; y: number; w: number; h: number; label: string };

  let box = $state<Drawn | null>(null);
  // Bumped for each new box, so its entrance and Yoru's point start over.
  let key = $state(0);
  let reaction = $state<{ name: string; at: number } | null>(null);

  function set(next: Drawn | null) {
    if (next) {
      box = next;
      key += 1;
      // He points once he's there.
      setTimeout(() => (reaction = { name: "point", at: Date.now() }), 260);
    } else {
      box = null;
    }
  }

  void call<Drawn | null>("guide_box").then(set);
  on<Drawn | null>("guide-box", set);

  /** Room round the place inside the ring. */
  const PAD = 6;
  /** From the ring to the island. */
  const GAP = 22;
  /** Off the screen's edges. */
  const MARGIN = 12;
  const YORU = 84;

  // The island's size, guessed from the label: it's laid out before it's measured.
  const size = $derived.by(() => {
    const text = box?.label ?? "";
    const w = text ? Math.min(400, YORU + 22 + Math.min(text.length, 40) * 8.4) : YORU + 8;
    const lines = text ? Math.ceil((text.length * 8.4) / (w - YORU - 22)) : 1;
    return { w, h: Math.max(YORU + 8, 26 + lines * 21) };
  });

  // Right of the place, else left, else below, else above; always on screen.
  const island = $derived.by(() => {
    if (!box) return null;
    const sw = window.innerWidth;
    const sh = window.innerHeight;
    const ring = { l: box.x - PAD, t: box.y - PAD, r: box.x + box.w + PAD, b: box.y + box.h + PAD };
    const middleY = (ring.t + ring.b) / 2 - size.h / 2;
    const middleX = (ring.l + ring.r) / 2 - size.w / 2;
    const clamp = (v: number, max: number) => Math.max(MARGIN, Math.min(v, max - MARGIN));
    // Beside it may slide up or down to stay on screen, above or below sideways.
    const tries = [
      { x: ring.r + GAP, y: clamp(middleY, sh - size.h), side: "right" },
      { x: ring.l - GAP - size.w, y: clamp(middleY, sh - size.h), side: "left" },
      { x: clamp(middleX, sw - size.w), y: ring.b + GAP, side: "below" },
      { x: clamp(middleX, sw - size.w), y: ring.t - GAP - size.h, side: "above" },
    ];
    const fits = (p: { x: number; y: number }) => p.x >= MARGIN && p.y >= MARGIN && p.x + size.w <= sw - MARGIN && p.y + size.h <= sh - MARGIN;
    const at = tries.find(fits) ?? tries[0];
    return { x: clamp(at.x, sw - size.w), y: clamp(at.y, sh - size.h), side: at.side };
  });

  // Yoru looks at the place, from his own middle.
  const gaze = $derived.by(() => {
    if (!box || !island) return null;
    const ex = island.x + 8 + YORU / 2;
    const ey = island.y + size.h / 2;
    const dx = box.x + box.w / 2 - ex;
    const dy = box.y + box.h / 2 - ey;
    const far = Math.max(1, Math.hypot(dx, dy));
    // Mirrored when the place is on his left (his pointing hand is the right one).
    const mirrored = dx < 0;
    return { x: ((mirrored ? -dx : dx) / far) * 0.9, y: (dy / far) * 0.9, movedAt: key, mirrored };
  });
</script>

{#if box && island}
  {#key key}
    <div class="ring" out:fade={{ duration: 200 }} style:left="{box.x - PAD}px" style:top="{box.y - PAD}px" style:width="{box.w + PAD * 2}px" style:height="{box.h + PAD * 2}px">
      <i class="ripple" aria-hidden="true"></i>
    </div>
    <div class="island {island.side}" out:fade={{ duration: 200 }} style:left="{island.x}px" style:top="{island.y}px" style:width="{size.w}px" style:min-height="{size.h}px">
      <span class="yoru" class:mirrored={gaze?.mirrored}><YoruBoard board="live" size={YORU} {gaze} {reaction} /></span>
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
  .ring {
    position: fixed;
    box-sizing: border-box;
    border-radius: 12px;
    border: 2.5px solid var(--pearl, #ece9f5);
    /* The hairline keeps it seen on light windows; the wide shadow dims the rest. */
    box-shadow:
      0 0 0 1.5px rgba(23, 21, 31, 0.85),
      0 0 22px 4px rgba(236, 233, 245, 0.55),
      0 0 0 200vmax rgba(10, 9, 14, 0.24);
    animation:
      ring-in 360ms cubic-bezier(0.2, 0.9, 0.3, 1.2) both,
      breathe 1.8s ease-in-out 360ms infinite alternate;
    pointer-events: none;
  }
  .ripple {
    position: absolute;
    inset: -3px;
    border-radius: 13px;
    border: 2px solid var(--pearl, #ece9f5);
    animation: ripple 1.8s ease-out 360ms infinite;
  }
  .island {
    position: fixed;
    box-sizing: border-box;
    display: flex;
    align-items: center;
    gap: 2px;
    padding: 4px 20px 4px 4px;
    border-radius: 999px;
    background: #000;
    color: #fff;
    box-shadow:
      0 0 0 1px rgba(255, 255, 255, 0.1),
      0 14px 40px rgba(0, 0, 0, 0.45);
    animation:
      island-in 420ms cubic-bezier(0.2, 0.9, 0.3, 1.15) 80ms both,
      float 3.2s ease-in-out 500ms infinite;
    pointer-events: none;
  }
  .island:has(.label) {
    border-radius: 40px;
  }
  .yoru {
    flex: none;
    display: grid;
    border-radius: 50%;
  }
  .yoru.mirrored {
    transform: scaleX(-1);
  }
  .label {
    font:
      600 16px/21px var(--sans, -apple-system, BlinkMacSystemFont, sans-serif);
    letter-spacing: -0.01em;
    text-wrap: pretty;
  }
  /* It comes out of the side that faces the place. */
  .right {
    --from: translateX(-14px);
  }
  .left {
    --from: translateX(14px);
  }
  .below {
    --from: translateY(-14px);
  }
  .above {
    --from: translateY(14px);
  }
  @keyframes island-in {
    from {
      opacity: 0;
      transform: var(--from) scale(0.9);
    }
  }
  @keyframes float {
    50% {
      transform: translateY(-3px);
    }
  }
  @keyframes ring-in {
    from {
      opacity: 0;
      transform: scale(1.35);
    }
  }
  @keyframes breathe {
    to {
      border-color: rgba(236, 233, 245, 0.7);
      box-shadow:
        0 0 0 1.5px rgba(23, 21, 31, 0.85),
        0 0 30px 8px rgba(236, 233, 245, 0.35),
        0 0 0 200vmax rgba(10, 9, 14, 0.24);
    }
  }
  @keyframes ripple {
    from {
      opacity: 0.8;
      transform: scale(1);
    }
    to {
      opacity: 0;
      transform: scale(1.3);
    }
  }
</style>
