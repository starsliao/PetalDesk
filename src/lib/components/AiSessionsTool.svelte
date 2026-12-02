<script lang="ts">
  import { onMount } from "svelte";

  let host: HTMLDivElement;

  onMount(() => {
    let unmount: (() => void) | undefined;
    let disposed = false;
    void import("$lib/ai-sessions/mount").then((module) => {
      if (disposed) return;
      unmount = module.mountAiSessions(host);
    });
    return () => {
      disposed = true;
      unmount?.();
    };
  });
</script>

<div class="ai-sessions-tool" bind:this={host}></div>

<style>
  .ai-sessions-tool {
    height: 100vh;
    width: 100vw;
    overflow: hidden;
  }
</style>
