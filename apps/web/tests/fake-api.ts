import type { Page } from "@playwright/test";

export async function fakeApi(
  page: Page,
  start: { claimed?: boolean; authenticated?: boolean; capture?: string; speakers?: object[] },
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
    speakers: [] as object[],
    mounted: true,
    streaming: { targets: [] as object[] },
    storage: { record_dir: "/srv/records" },
    bodies: [] as unknown[],
    ...start,
  };
  const view = () => ({
    revision: state.revision,
    requested: { input: state.input, streaming: state.streaming, storage: state.storage },
    effective: {
      input: effective,
      streaming: { targets: [] },
      storage: { record_dir: "/srv/records" },
    },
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
      const { revision, settings } = request.postDataJSON();
      if (revision !== state.revision)
        return route.fulfill({ status: 409, json: { error: "settings changed" } });
      Object.assign(state.input, settings.input);
      Object.assign(state.streaming, settings.streaming);
      Object.assign(state.storage, settings.storage);
      state.revision++;
      return route.fulfill({ json: view() });
    }
    if (key === "GET /api/status")
      return route.fulfill({
        json: {
          rms_dbfs: -18.4,
          parity: { capture: state.capture },
          record: { mounted: state.mounted, free_mb: 30720 },
        },
      });
    if (key === "GET /api/speakers") return route.fulfill({ json: { speakers: state.speakers } });
    return route.fulfill({ status: 404 });
  });
  return state;
}
