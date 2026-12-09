// The Vite SPA member of the multi-service example: a *static* Encore frontend
// (encore.frontend.json), so it ships only browser code. `encore run` starts
// its Vite dev server when its stable local origin is first opened.
//
// The browser can't call the gateway cross-origin (the backend services set no
// CORS headers), so vite.config.ts proxies same-origin `/api/*` to it.

// The four backend services, in the order they render.
const SERVICES = ["go", "typescript", "python", "rust"] as const;

type Greetings = Record<string, { greeting: string; whoami: string }>;

/** Every service's greeting and liveness line, collected by the TypeScript
 * service's `GET /greetings`. */
async function load(): Promise<Greetings> {
  const res = await fetch("/api/greetings");
  if (!res.ok) throw new Error(`${res.status} ${res.statusText}`);
  return (await res.json()) as Greetings;
}

/** Renders a placeholder card per service, then fills them in once loaded. */
function render() {
  const root = document.querySelector<HTMLElement>("#services")!;
  const data = load();

  for (const service of SERVICES) {
    const card = document.createElement("article");
    card.className = "card";
    card.innerHTML = `
      <h2>${service}</h2>
      <p class="greeting">loading…</p>
      <p class="whoami"></p>`;
    root.appendChild(card);

    const greeting = card.querySelector<HTMLElement>(".greeting")!;
    const whoami = card.querySelector<HTMLElement>(".whoami")!;
    data
      .then((all) => {
        const view = all[service];
        if (!view) throw new Error("missing from /greetings");
        greeting.textContent = view.greeting;
        whoami.textContent = view.whoami;
      })
      .catch((err: unknown) => {
        greeting.textContent = `unreachable: ${(err as Error).message}`;
        card.classList.add("error");
      });
  }
}

render();
