<script lang="ts">
  import { MFA_LOGOS } from "../mfa-icons";

  interface Props {
    value?: string | null;
    onselect?: (icon: string) => void;
    disabled?: boolean;
  }

  let { value = "", onselect, disabled = false }: Props = $props();
</script>

<div class="logo-picker" role="group" aria-label="常用LOGO">
  <span class="logo-picker-label">常用LOGO</span>
  <div class="logo-row">
    {#each MFA_LOGOS as logo (logo.id)}
      {@const selected = value === `logo:${logo.id}`}
      <button
        type="button"
        class:selected={selected}
        disabled={disabled}
        title={logo.label}
        aria-label={`使用 ${logo.label} 图标`}
        aria-pressed={selected}
        onclick={() => onselect?.(`logo:${logo.id}`)}
      >
        <img class:wide={logo.wide} src={logo.src} alt="" aria-hidden="true" draggable="false" />
      </button>
    {/each}
  </div>
</div>

<style>
  .logo-picker { display: grid; gap: 5px; min-width: 0; }
  .logo-picker-label { color: #504b54; font-size: 11.5px; font-weight: 600; }
  .logo-row { display: flex; flex-wrap: wrap; gap: 5px; }
  .logo-row button {
    display: grid;
    width: 34px;
    height: 34px;
    padding: 0;
    flex: 0 0 34px;
    place-items: center;
    background: #f5f4f6;
    border: 1px solid transparent;
    border-radius: 50%;
    cursor: pointer;
    transition: background 120ms ease, border-color 120ms ease, box-shadow 120ms ease;
  }
  .logo-row button:hover { background: #eee8f5; }
  .logo-row button:focus-visible { border-color: #9878bf; outline: 0; box-shadow: 0 0 0 2px rgb(104 69 173 / 18%); }
  .logo-row button.selected { background: #fff; border-color: #9878bf; box-shadow: 0 0 0 2px #e9def6; }
  .logo-row button:disabled { cursor: not-allowed; opacity: .55; }
  .logo-row img { width: 80%; height: 80%; object-fit: contain; pointer-events: none; }
  .logo-row img.wide { width: 92%; height: 92%; }
</style>
