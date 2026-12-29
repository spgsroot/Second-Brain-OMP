// Load this instead of the normal adapter, never alongside it.
import type {ExtensionAPI} from '@earendil-works/pi-coding-agent';
import {install} from '../pi-extension';
import {semantic} from './semantic.mjs';

export default function experiment(pi: ExtensionAPI) {
  install(pi, (project,rpc) => {
    const config = JSON.parse(process.env.PI_BRAIN_SEMANTIC ?? '{}');
    return semantic({...config, auto:config.auto === true},project,rpc);
  });
}
