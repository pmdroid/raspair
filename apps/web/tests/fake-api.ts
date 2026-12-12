import type { Page } from "@playwright/test";

export async function fakeApi(
  page: Page,
  start: { claimed?: boolean; authenticated?: boolean; capture?: string },
) {
  const effective = { capture_device: "hw:0", sample_rate: 48000, bits: 24, channels: 2 };
  const state = {
    claimed: false,
    authenticated: false,
    capture: "alsa",
    fail: "",
    status: 0,
    revision: 1,
    input: { ...effective },
    bodies: [] as unknown[],
    ...start,
  };
  const view = () => ({
    revision: state.revision,
    requested: { input: state.input, storage: { record_dir: "/srv/records" } },
    effective: { input: effective, storage: { record_dir: "/srv/records" } },
    pending: Object.keys(effective)
      .filter((k) => effective[k as keyof typeof effective] !== state.input[k as "bits"])
      .map((k) => `input.${k}`),
    apply: { "input.sample_rate": "capture_restart", "input.capture_device": "capture_restart" },
  });
  await page.route("**/api/**", async (route) => {
    const request = route.request();
    const key = `${request.method()} ${new URL(request.url()).pathname}`;
    if (request.method() !== "GET") state.bodies.push(request.postDataJSON());
    if (state.fail === key) return route.abort("internetdisconnected");
    if (state.status && key.startsWith("P"))
      return route.fulfill({ status: state.status, json: {} });
    const access = () => ({ claimed: state.claimed, authenticated: state.authenticated });
    if (key === "GET /api/access") return route.fulfill({ json: access() });
    if (key === "POST /api/access/claim" || key === "POST /api/access/login") {
      Object.assign(state, { claimed: true, authenticated: true });
      return route.fulfill({ json: access() });
    }
    if (!state.authenticated) return route.fulfill({ status: 401 });
    if (key === "GET /api/settings") return route.fulfill({ json: view() });
    if (key === "PUT /api/settings") {
      Object.assign(state.input, request.postDataJSON().settings.input);
      state.revision++;
      return route.fulfill({ json: view() });
    }
    if (key === "GET /api/status")
      return route.fulfill({ json: { rms_dbfs: -18.4, parity: { capture: state.capture } } });
    return route.fulfill({ status: 404 });
  });
  return state;
}
