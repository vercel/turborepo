<script lang="ts">
	import { newCounter } from './counter.svelte';

	const _counter = newCounter();
</script>

<button onclick={() => _counter.decrement()}>-</button>

<span>Current count: {_counter.count}</span>

<button onclick={() => _counter.increment()}>+</button>
