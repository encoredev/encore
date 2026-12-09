// The Next.js member of the multi-service example: a *service-hosted* Encore
// frontend. Unlike the static Vite SPA, it is declared as a backend service
// (encore.service.json with a `frontend` section), so it runs trusted
// server-side code and — being a real Service — could reach backend infra
// (databases, secrets, service calls) directly.
//
// This Server Component fetches every backend service's greeting
// *server-side* from the TypeScript service's `GET /greetings` through the
// gateway, then sends the browser fully-rendered HTML. Server to server, there
// is no CORS to contend with (contrast the SPA, which must proxy).

// Always render at request time so each load reflects the live services (and
// so `next build` doesn't try to reach them while prerendering).
export const dynamic = "force-dynamic";

// Where the "api" gateway is is this app's to say: API_URL, else its local
// address. Server-side code reads it from the environment.
// Its path on the app port, which resolves from server-side code wherever
// `api.localhost` does not.
const gateway = process.env.API_URL ?? "http://localhost:4000/api";

// The four backend services, in the order they render.
const SERVICES = ["go", "typescript", "python", "rust"] as const;

interface ServiceView {
  service: string;
  greeting: string;
  whoami: string;
  error?: boolean;
}

type Greetings = Record<string, { greeting: string; whoami: string }>;

async function fetchServices(): Promise<ServiceView[]> {
  try {
    const r = await fetch(`${gateway}/greetings`, { cache: "no-store" });
    if (!r.ok) throw new Error(`${r.status} ${r.statusText}`);
    const all = (await r.json()) as Greetings;
    return SERVICES.map((service) => {
      const view = all[service];
      return view
        ? { service, ...view }
        : { service, greeting: "missing from /greetings", whoami: "", error: true };
    });
  } catch (err) {
    const greeting = `unreachable: ${(err as Error).message}`;
    return SERVICES.map((service) => ({ service, greeting, whoami: "", error: true }));
  }
}

export default async function Home() {
  const results = await fetchServices();

  return (
    <main>
      <h1>multi-service-example</h1>
      <p className="lede">
        A Next.js app <strong>hosted as a backend service</strong>. This page is
        server-rendered: it fetched every service&apos;s greeting through the
        gateway before sending you any HTML.
      </p>
      <section className="grid">
        {results.map((r) => (
          <article key={r.service} className={r.error ? "card error" : "card"}>
            <h2>{r.service}</h2>
            <p className="greeting">{r.greeting}</p>
            <p className="whoami">{r.whoami}</p>
          </article>
        ))}
      </section>
    </main>
  );
}
