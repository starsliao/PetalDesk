<script lang="ts">
  import { logoFromIcon, normalizeMfaIcon } from "../mfa-icons";

  interface Props {
    value?: string | null;
    class?: string;
  }

  let { value = "🔐", class: className = "" }: Props = $props();

  const logo = $derived(logoFromIcon(value));
</script>

{#if logo}
  <img class="mfa-logo {className}" class:wide={logo.wide} src={logo.src} alt="" aria-hidden="true" draggable="false" />
{:else}
  <span class="mfa-emoji {className}" aria-hidden="true">{normalizeMfaIcon(value)}</span>
{/if}

<style>
  .mfa-logo {
    display: block;
    width: var(--mfa-logo-size, 72%);
    height: var(--mfa-logo-size, 72%);
    object-fit: contain;
    pointer-events: none;
    user-select: none;
  }

  .mfa-logo.wide {
    width: var(--mfa-logo-wide-size, 86%);
    height: var(--mfa-logo-wide-size, 86%);
  }

  .mfa-emoji {
    display: block;
    line-height: 1;
  }
</style>
