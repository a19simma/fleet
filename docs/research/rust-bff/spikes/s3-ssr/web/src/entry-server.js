import { render as svelteRender } from 'svelte/server';
import App from './App.svelte';

export function render(propsJson) {
  const { head, body } = svelteRender(App, { props: JSON.parse(propsJson) });
  return JSON.stringify({ head, body });
}
