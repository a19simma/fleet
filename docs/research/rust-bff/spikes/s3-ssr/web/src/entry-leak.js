import { render as svelteRender } from 'svelte/server';
import Leak from './Leak.svelte';

export function render() {
  const { head, body } = svelteRender(Leak, { props: {} });
  return JSON.stringify({ head, body });
}
