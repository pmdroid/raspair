import { expect, test } from "@playwright/test";
import { fakeApi } from "./fake-api";

const heading = (name: string) => ({ name, exact: true, level: 2 }) as const;

test("claim completes setup and resumes after reload", async ({ page }) => {
  const api = await fakeApi(page, {});
  await page.goto("/");
  await expect(page.getByRole("heading", heading("Claim this RaspAir"))).toBeVisible();
  await page.getByLabel("Setup code").fill("one-time-code");
  await page.getByLabel("Admin passphrase").fill("correct horse");
  await page.getByLabel("Admin passphrase").press("Enter");
  expect(api.bodies[0]).toEqual({ credential: "one-time-code", passphrase: "correct horse" });
  await expect(page.getByRole("heading", heading("Input"))).toBeFocused();
  await page.getByLabel("Sample rate").selectOption("96000");
  await page.getByRole("button", { name: "Apply and continue" }).click();
  await expect(page.getByRole("status")).toHaveText("Input working · -18 dBFS");
  await page.reload();
  await expect(page.getByRole("heading", heading("Levels"))).toBeVisible();
  await page.getByRole("button", { name: "Continue", exact: true }).click();
  await expect(page.getByText("No speakers found on this network.")).toBeVisible();
  await expect(page.getByText("Recording only, no speakers")).toBeVisible();
  await page.getByRole("button", { name: "Apply and continue" }).click();
  await expect(page.getByText("30.0 GB free")).toBeVisible();
  await page.getByRole("button", { name: "Apply and continue" }).click();
  await expect(page.locator(".setup-summary")).toContainText("hw:0 · 48000 Hz · 24 bit");
  await expect(page.locator(".setup-summary")).toContainText("SpeakersRecording only");
  expect(api.bodies.slice(-2)).toEqual([
    { revision: 2, settings: { streaming: { targets: [] } } },
    { revision: 3, settings: { storage: { record_dir: "/srv/records" } } },
  ]);
  await expect(page.locator(".restart-note")).toContainText("input.sample_rate (capture_restart)");
  await page.getByRole("button", { name: "Finish setup" }).click();
  await page.reload();
  await expect(page.getByRole("heading", { name: "Your listening room" })).toBeVisible();
});

test("failed claim and apply keep entered values offline on a phone", async ({ page }, info) => {
  test.skip(info.project.name !== "mobile");
  const external: string[] = [];
  page.on(
    "request",
    (r) => void (new URL(r.url()).hostname !== "127.0.0.1" && external.push(r.url())),
  );
  const api = await fakeApi(page, {});
  await page.goto("/");
  api.fail = "POST /api/access/claim";
  await page.getByLabel("Setup code").fill("one-time-code");
  await page.getByLabel("Admin passphrase").fill("correct horse");
  await page.getByRole("button", { name: "Claim device" }).click();
  await expect(page.getByRole("alert")).toContainText("could not be reached");
  Object.assign(api, { fail: "", status: 403 });
  await page.getByRole("button", { name: "Claim device" }).click();
  await expect(page.getByRole("alert")).toContainText("setup code was not accepted");
  await expect(page.getByLabel("Setup code")).toHaveValue("one-time-code");
  await expect(page.getByLabel("Admin passphrase")).toHaveValue("correct horse");
  api.status = 0;
  await page.getByRole("button", { name: "Claim device" }).click();
  api.fail = "PUT /api/settings";
  await page.getByLabel("Capture device").fill("hw:1");
  await page.getByRole("button", { name: "Apply and continue" }).click();
  await expect(page.getByRole("alert")).toContainText("could not be reached");
  await expect(page.getByLabel("Capture device")).toHaveValue("hw:1");
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  expect(external).toEqual([]);
});

test("setup cannot report a working input when capture failed", async ({ page }) => {
  const api = await fakeApi(page, { claimed: true, authenticated: true, capture: "silence" });
  await page.goto("/");
  await page.getByRole("button", { name: "Apply and continue" }).click();
  await expect(page.getByRole("status")).toHaveText("No working input: capture reports silence");
  await expect(page.getByRole("button", { name: "Continue", exact: true })).toBeDisabled();
  api.capture = "alsa";
  await expect(page.getByRole("button", { name: "Continue", exact: true })).toBeEnabled();
});

test("a claimed device asks for the passphrase without the setup code", async ({ page }) => {
  const api = await fakeApi(page, { claimed: true });
  await page.addInitScript(() => localStorage.setItem("raspair-setup", "done"));
  await page.goto("/#recordings");
  await expect(page.getByLabel("Setup code")).toHaveCount(0);
  await page.getByLabel("Admin passphrase").fill("correct horse");
  await page.getByRole("button", { name: "Sign in" }).click();
  await expect(page.getByRole("heading", { name: "Your record collection" })).toBeVisible();
  expect(api.bodies).toEqual([{ passphrase: "correct horse" }]);
});

test("selected speakers are sent as targets after a revision conflict", async ({ page }) => {
  const den = { name: "Den", ip: "192.0.2.1", device_id: "AA", port: 7000, type: "airplay" };
  const api = await fakeApi(page, { claimed: true, authenticated: true });
  api.speakers = [
    { ...den, model: "HomePod" },
    { ...den, name: "Kitchen", ip: "192.0.2.2" },
  ];
  await page.addInitScript(() => localStorage.setItem("raspair-setup", "3"));
  await page.goto("/");
  await expect(page.getByRole("heading", heading("Speakers"))).toBeFocused();
  await page.getByLabel("Play in Den").check();
  api.revision = 7;
  await page.getByRole("button", { name: "Apply and continue" }).click();
  await expect(page.getByRole("alert")).toContainText("settings changed");
  await expect(page.getByLabel("Play in Den")).toBeChecked();
  await page.getByRole("button", { name: "Apply and continue" }).click();
  await expect(page.getByRole("heading", heading("Storage"))).toBeVisible();
  expect(api.bodies.at(-1)).toEqual({ revision: 7, settings: { streaming: { targets: [den] } } });
  await page.getByRole("button", { name: "Apply and continue" }).click();
  await expect(page.locator(".setup-summary")).toContainText("SpeakersDen");
});

test("failed storage apply keeps the folder on a phone", async ({ page }, info) => {
  test.skip(info.project.name !== "mobile");
  const api = await fakeApi(page, { claimed: true, authenticated: true });
  api.mounted = false;
  await page.addInitScript(() => localStorage.setItem("raspair-setup", "4"));
  await page.goto("/");
  await expect(page.getByText("Storage is not mounted")).toBeVisible();
  await page.getByLabel("Recording folder").fill("/media/usb/records");
  api.fail = "PUT /api/settings";
  await page.getByRole("button", { name: "Apply and continue" }).click();
  await expect(page.getByRole("alert")).toContainText("could not be reached");
  await expect(page.getByLabel("Recording folder")).toHaveValue("/media/usb/records");
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
});
