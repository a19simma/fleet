import { hydrate } from 'svelte';
import App from './App.svelte';

const target = document.getElementById('app');
const props = JSON.parse(document.getElementById('props').textContent);
hydrate(App, { target, props });
