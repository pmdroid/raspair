import { useEffect, useRef, useState } from "react";
import type { FormEvent } from "react";
import { ArrowLeft, ArrowRight, Check, Cpu, KeyRound, Waves } from "lucide-react";
import { Field } from "./components";

export type Access = { claimed: boolean; authenticated: boolean };
type Group = Record<string, unknown>;
type View = {
  revision: number;
  effective: Record<string, Group>;
  requested: Record<string, Group>;
  pending: string[];
  apply: Record<string, string>;
};
type Status = {
  rms_dbfs: number;
  parity: { capture: string };
};
type Draft = { device: string; rate: string; bits: string };

const steps = ["Claim device", "Input", "Levels", "Finish"];
const icons = [KeyRound, Cpu, Waves, Check];
const progressKey = "raspair-setup";
const offline = "RaspAir could not be reached. Check the connection and try again.";
const accessErrors: Record<number, string> = {
  400: "Use a passphrase with at least 8 characters.",
  401: "That passphrase is not correct.",
  403: "That setup code was not accepted. Check the code printed during installation.",
  409: "This device is already claimed. Sign in with its admin passphrase.",
};

function stored() {
  try {
    return localStorage.getItem(progressKey) ?? "";
  } catch {
    return "";
  }
}

export const setupDone = () => stored() === "done";
const savedStep = () => Math.min(Number(stored()) || 1, steps.length - 1);

function remember(value: string) {
  try {
    localStorage.setItem(progressKey, value);
  } catch {}
}

export async function request<T>(path: string, init?: RequestInit): Promise<T> {
  let response: Response;
  try {
    response = await fetch(path, {
      ...init,
      credentials: "same-origin",
      headers: { "content-type": "application/json" },
    });
  } catch {
    throw new Error(offline);
  }
  const body = await response.json().catch(() => ({}));
  if (!response.ok)
    throw Object.assign(new Error(body.error ?? accessErrors[response.status] ?? offline), {
      status: response.status,
    });
  return body as T;
}

export function captureWorking(status: Status | null) {
  return !!status && ["alsa", "cpal"].includes(status.parity.capture);
}

export default function Setup({
  access,
  onAccess,
  finish,
}: {
  access: Access;
  onAccess: (access: Access) => void;
  finish: () => void;
}) {
  const [step, setStep] = useState(access.authenticated ? savedStep : 0);
  const [credential, setCredential] = useState("");
  const [passphrase, setPassphrase] = useState("");
  const [view, setView] = useState<View | null>(null);
  const [draft, setDraft] = useState<Draft | null>(null);
  const [status, setStatus] = useState<Status | null>(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const heading = useRef<HTMLHeadingElement>(null);
  const loginOnly = access.claimed && !access.authenticated;
  const working = captureWorking(status);

  useEffect(() => {
    if (!access.authenticated) return;
    request<View>("/api/settings")
      .then((next) => {
        setView(next);
        const { input } = next.requested;
        setDraft(
          (current) =>
            current ?? {
              device: String(input.capture_device),
              rate: String(input.sample_rate),
              bits: String(input.bits),
            },
        );
      })
      .catch((e: Error) => setError(e.message));
  }, [access.authenticated]);

  useEffect(() => {
    if (step > 0) heading.current?.focus();
    if (step < 2) return;
    const poll = () =>
      request<Status>("/api/status")
        .then(setStatus)
        .catch(() => setStatus(null));
    void poll();
    const timer = window.setInterval(poll, 1000);
    return () => window.clearInterval(timer);
  }, [step]);

  function go(next: number) {
    setError("");
    if (next > 0 && next < steps.length && !setupDone()) remember(String(next));
    setStep(next);
  }

  async function submitAccess(event: FormEvent) {
    event.preventDefault();
    setBusy(true);
    setError("");
    try {
      const path = loginOnly ? "/api/access/login" : "/api/access/claim";
      const body = loginOnly ? { passphrase } : { credential, passphrase };
      onAccess(await request<Access>(path, { method: "POST", body: JSON.stringify(body) }));
      go(savedStep());
    } catch (e) {
      const failure = e as Error & { status?: number };
      setError(failure.message);
      if (failure.status === 409) onAccess({ claimed: true, authenticated: false });
    } finally {
      setBusy(false);
    }
  }

  async function apply(settings: Record<string, Group>) {
    if (!view) return;
    setBusy(true);
    setError("");
    try {
      const next = await request<View>("/api/settings", {
        method: "PUT",
        body: JSON.stringify({ revision: view.revision, settings }),
      });
      setView(next);
      go(step + 1);
    } catch (e) {
      setError((e as Error).message);
      if ((e as { status?: number }).status === 409)
        request<View>("/api/settings").then(setView, () => {});
    } finally {
      setBusy(false);
    }
  }

  function next() {
    if (!draft) return;
    if (step === 1)
      void apply({
        input: { capture_device: draft.device, sample_rate: +draft.rate, bits: +draft.bits },
      });
    else if (step === 3) {
      remember("done");
      finish();
    } else go(step + 1);
  }

  const Icon = icons[step];
  const effective = view?.effective;
  const health = (
    <output className="connection-note">
      {working
        ? `Input working · ${Math.round(status!.rms_dbfs)} dBFS`
        : status
          ? `No working input: capture reports ${status.parity.capture}`
          : "Checking capture…"}
    </output>
  );
  return (
    <div className="setup-page">
      <div className="page-heading">
        <div>
          <h1>A home for your records</h1>
          <p>Let's get your Raspberry Pi ready to listen.</p>
        </div>
      </div>
      <ol className="setup-progress" aria-label="Setup progress">
        {steps.map((label, index) => (
          <li
            key={label}
            aria-current={step === index ? "step" : undefined}
            className={index <= step ? "reached" : ""}
          >
            <span>{index < step ? <Check size={14} /> : index + 1}</span>
            {label}
          </li>
        ))}
      </ol>
      <section className="setup-card panel">
        <div className="setup-symbol">
          <Icon size={30} />
        </div>
        <h2 ref={heading} tabIndex={-1}>
          {step === 0 ? (loginOnly ? "Sign in to RaspAir" : "Claim this RaspAir") : steps[step]}
        </h2>
        {step === 0 && (
          <form className="setup-fields" onSubmit={submitAccess}>
            {!loginOnly && (
              <label className="field">
                <span>Setup code</span>
                <input
                  value={credential}
                  autoComplete="one-time-code"
                  required
                  onChange={(e) => setCredential(e.target.value)}
                />
                <small>Printed by the installer and stored in setup-credential.</small>
              </label>
            )}
            <label className="field">
              <span>Admin passphrase</span>
              <input
                type="password"
                value={passphrase}
                minLength={loginOnly ? undefined : 8}
                autoComplete={loginOnly ? "current-password" : "new-password"}
                required
                onChange={(e) => setPassphrase(e.target.value)}
              />
            </label>
            {error && (
              <p className="form-error" role="alert">
                {error}
              </p>
            )}
            <div className="form-actions">
              <span />
              <button className="primary" disabled={busy}>
                {loginOnly ? "Sign in" : "Claim device"} <ArrowRight size={16} />
              </button>
            </div>
          </form>
        )}
        {step > 0 && (
          <div className="setup-fields">
            {!draft && !error && <p>Loading device settings…</p>}
            {draft && step === 1 && (
              <>
                <label className="field">
                  <span>Capture device</span>
                  <input
                    value={draft.device}
                    onChange={(e) => setDraft({ ...draft, device: e.target.value })}
                  />
                </label>
                <div className="metadata-fields">
                  <Field
                    label="Sample rate"
                    value={draft.rate}
                    options={["44100", "48000", "96000", "192000"]}
                    onChange={(rate) => setDraft({ ...draft, rate })}
                  />
                  <Field
                    label="Bit depth"
                    value={draft.bits}
                    options={["16", "24", "32"]}
                    onChange={(bits) => setDraft({ ...draft, bits })}
                  />
                </div>
              </>
            )}
            {step === 2 && (
              <>
                <meter
                  aria-label="Input level"
                  min={-90}
                  max={0}
                  value={working ? status!.rms_dbfs : -90}
                />
                {health}
              </>
            )}
            {step === 3 && effective && (
              <>
                <dl className="setup-summary">
                  <div>
                    <dt>Input</dt>
                    <dd>
                      {String(effective.input.capture_device)} ·{" "}
                      {String(effective.input.sample_rate)} Hz · {String(effective.input.bits)} bit
                    </dd>
                  </div>
                  <div>
                    <dt>Recording folder</dt>
                    <dd>{String(effective.storage.record_dir)}</dd>
                  </div>
                </dl>
                {view.pending.length > 0 && (
                  <p className="restart-note">
                    Waiting for a restart:{" "}
                    {view.pending.map((key) => `${key} (${view.apply[key]})`).join(", ")}
                  </p>
                )}
                {health}
              </>
            )}
            {error && (
              <p className="form-error" role="alert">
                {error}
              </p>
            )}
          </div>
        )}
        {step > 0 && (
          <div className="form-actions">
            <button disabled={step === 1 || busy} onClick={() => go(step - 1)}>
              <ArrowLeft size={16} /> Back
            </button>
            <button
              className="primary"
              disabled={busy || !draft || (step > 1 && !working)}
              onClick={next}
            >
              {step === 3 ? "Finish setup" : step === 2 ? "Continue" : "Apply and continue"}
              <ArrowRight size={16} />
            </button>
          </div>
        )}
      </section>
    </div>
  );
}
