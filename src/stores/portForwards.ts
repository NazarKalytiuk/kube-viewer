// Port forwards the user started. They belong to the session, not to the
// detail panel they were started from: they keep running while the user
// browses other objects or contexts, until stopped.

import { type Accessor, createRoot, createSignal, onCleanup } from "solid-js";
import { api, type Subscription } from "../lib/api";
import type { ForwardRequest, ForwardStatus } from "../lib/types";

export interface PortForward {
  id: number;
  context: string;
  request: ForwardRequest;
  localPort: number;
  status: Accessor<ForwardStatus | null>;
}

function createPortForwards() {
  const [list, setList] = createSignal<PortForward[]>([]);
  const subscriptions = new Map<number, Subscription>();

  /** Starts a forward; rejects with the backend error (e.g. the port is in use). */
  async function start(context: string, request: ForwardRequest): Promise<PortForward> {
    // The first status can arrive before `start_port_forward` returns.
    const [status, setStatus] = createSignal<ForwardStatus | null>(null);
    const opened = await api.startPortForward({ context, request }, (next) => setStatus(next));
    subscriptions.set(opened.id, opened);
    const forward: PortForward = { id: opened.id, context, request, localPort: opened.localPort, status };
    setList((all) => [...all, forward]);
    return forward;
  }

  function stop(id: number) {
    subscriptions.get(id)?.close();
    subscriptions.delete(id);
    setList((all) => all.filter((f) => f.id !== id));
  }

  onCleanup(() => {
    for (const subscription of subscriptions.values()) subscription.close();
    subscriptions.clear();
  });

  return { list, start, stop };
}

export const portForwards = createRoot(createPortForwards);
