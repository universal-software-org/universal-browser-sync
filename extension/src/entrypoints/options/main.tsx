import '@/lib/ui.css';
import { render } from 'preact';

import { App } from './App';

render(<App />, document.querySelector<HTMLElement>('#app')!);
