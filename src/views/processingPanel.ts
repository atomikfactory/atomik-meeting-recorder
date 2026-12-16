import { store } from "../store";
import { escapeHtml } from "../util/escape";

type Step = { name: string; state: "done" | "running" | "waiting" | "failed" | "off"; detail: string };

const ICON: Record<Step["state"], string> = { done: "✓", running: "⟳", waiting: "…", failed: "✗", off: "–" };

function label(status: string) {
  return status.replaceAll("_", " ");
}

/// Maps one pipeline job's raw status string onto a display state.
function jobStep(name: string, job: { status: string; progress?: number; error: string | null } | undefined, idle: string): Step {
  if (!job) return { name, state: "waiting", detail: idle };
  const status = job.status;
  const error = job.error ? ` — ${job.error}` : "";
  if (status === "completed" || status === "created") return { name, state: "done", detail: "completed" };
  if (status === "failed") return { name, state: "failed", detail: `failed${error}` };
  if (status === "queued") return { name, state: "waiting", detail: "queued" };
  if (status.startsWith("waiting")) return { name, state: "waiting", detail: `${label(status)}${error}` };
  const progress = job.progress ? ` ${Math.round(job.progress)}%` : "";
  return { name, state: "running", detail: `${label(status)}${progress}` };
}

function stepsFor(id: string): Step[] {
  const find = <T extends { recording_id: string }>(jobs: T[]) => jobs.find((j) => j.recording_id === id);
  const off = (name: string): Step => ({ name, state: "off", detail: "off in settings" });
  const steps: Step[] = [jobStep("Transcript", find(store.transcriptionState.jobs), "not queued")];
  steps.push(store.diarizationState.enabled ? jobStep("Speakers", find(store.diarizationState.jobs), "waiting for transcript") : off("Speakers"));
  steps.push(store.summaryState.enabled ? jobStep("Summary", find(store.summaryState.jobs), "waiting for transcript") : off("Summary"));
  steps.push(store.compressionState.enabled ? jobStep("Compression", find(store.compressionState.jobs), "waiting") : off("Compression"));
  if (store.appflowyState.enabled) steps.push(jobStep("AppFlowy", find(store.appflowyState.jobs), "not exported"));
  if (store.atomikKbState.enabled) steps.push(jobStep("Atomik KB", find(store.atomikKbState.jobs), "not exported"));
  return steps;
}

function title(recording: { started_at: number; meeting_title?: string | null }) {
  const when = new Date(recording.started_at).toLocaleString([], { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" });
  return `${recording.meeting_title?.trim() || "Meeting"} · ${when}`;
}

/// Renders a compact, scrollable per-meeting list of every processing step,
/// newest first: what is running, done or failed (and why).
export function updateProcessingPanel() {
  const host = document.querySelector<HTMLElement>("#transcription-jobs");
  if (!host) return;
  const global = [
    store.transcriptionState.inhibited ? "Local transcription is temporarily inhibited." : "",
    store.transcriptionState.error ?? "",
    store.diarizationState.error ?? "",
    store.summaryState.error ?? "",
  ].filter(Boolean).map((text) => `<p class="recording-error" role="alert">${escapeHtml(text)}</p>`).join("");

  // Keep the user's open/closed choice and scroll position across the 1 s refresh.
  const userOpen = new Set<string>();
  const userClosed = new Set<string>();
  host.querySelectorAll<HTMLDetailsElement>("details").forEach((d) => {
    const id = d.dataset.id ?? "";
    (d.open ? userOpen : userClosed).add(id);
  });
  const scroll = host.querySelector<HTMLElement>(".proc-scroll")?.scrollTop ?? 0;

  const rows = store.recordingState.recent.slice(0, 12).map((recording) => {
    const steps = stepsFor(recording.recording_id);
    const failed = steps.some((s) => s.state === "failed");
    const running = steps.some((s) => s.state === "running");
    const id = recording.recording_id;
    const open = userOpen.has(id) || (!userClosed.has(id) && (failed || running));
    const body = steps
      .map((s) => `<li class="step step-${s.state}"><span class="step-icon" aria-hidden="true">${ICON[s.state]}</span><span class="step-name">${escapeHtml(s.name)}</span><span class="step-detail">${escapeHtml(s.detail)}</span></li>`)
      .join("");
    return `<details class="proc-meeting${failed ? " failed" : ""}"${open ? " open" : ""} data-id="${escapeHtml(id)}"><summary>${escapeHtml(title(recording))}</summary><ul>${body}</ul></details>`;
  }).join("") || "<small>No recordings yet.</small>";

  const html = `${global}<div class="proc-scroll">${rows}</div>`;
  if (host.dataset.html === html) return;
  host.dataset.html = html;
  host.innerHTML = html;
  const next = host.querySelector<HTMLElement>(".proc-scroll");
  if (next) next.scrollTop = scroll;
}
