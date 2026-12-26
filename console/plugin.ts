import { execFile } from "node:child_process";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import type { ConsoleHost, ConsolePlugin, ConsoleProvider } from "@staix/agent-console/contract";

const run = promisify(execFile);
const binary = fileURLToPath(new URL("../ajob", import.meta.url));

interface Job {
  id: string;
  inventory: string;
  dueAt: number | null;
  outcome: string;
  verification: string;
  nextAt: number | null;
  failure: { outcome: string; exitCode: number | null; finishedAt: number | null } | null;
}

// Keep the browser module self-contained. The host supplies snapshots and
// renders table cells as text. The panel only reads.
function panel({ mount, ui, onSnapshot }: ConsoleHost) {
  let selected: string | undefined;
  let last: { mode?: unknown; jobs?: unknown; error?: unknown } | undefined;
  const words = (value: string) => value.replaceAll("_", " ");
  const time = (seconds: number | null) => {
    if (seconds === null) return "None";
    const date = new Date(seconds * 1000);
    return Number.isNaN(date.getTime()) ? "Unknown" : date.toISOString().slice(0, 16).replace("T", " ");
  };
  const failed = (failure: Job["failure"]) => {
    if (!failure) return "None";
    const code = failure.exitCode === null ? "" : ` with code ${failure.exitCode}`;
    const at = failure.finishedAt === null ? "" : `, ${time(failure.finishedAt)}`;
    return words(failure.outcome) + code + at;
  };
  const render = () => {
    if (!last) return;
    if (!Array.isArray(last.jobs)) {
      const hint = last.error === "workspace"
        ? "Set the workspace of ajob in Agent Suite, run asuite sync --tools ajob and restart the console."
        : "Check the installed package and run ajob doctor in the configured workspace.";
      mount.replaceChildren(ui.empty("Job status unavailable", hint));
      return;
    }
    // The parameter only picks a row of this list.
    const jobs = last.jobs.filter((job: Job) => selected === undefined || job.id === selected);
    const view = jobs.length === 0
      ? selected === undefined
        ? ui.empty("No jobs", "The configured workspace has no ajob jobs.")
        : ui.empty("Job not found", "The configured workspace does not list this job.")
      : ui.table({
        caption: last.mode === "simulated" ? "Jobs (simulated)" : "Jobs",
        columns: [
          { key: "id", label: "Job" },
          { key: "inventory", label: "Registration" },
          { key: "due", label: "Latest due (UTC)" },
          { key: "outcome", label: "Outcome" },
          { key: "verification", label: "Verification" },
          { key: "next", label: "Next (UTC)" },
          { key: "failure", label: "Open failure (UTC)" },
        ],
        rows: jobs.map((job: Job) => ({
          id: job.id,
          inventory: job.inventory,
          due: time(job.dueAt),
          outcome: words(job.outcome),
          verification: job.verification,
          next: time(job.nextAt),
          failure: failed(job.failure),
        })),
      });
    if (selected === undefined) mount.replaceChildren(view);
    else mount.replaceChildren(ui.link({ panel: "jobs" }, "All jobs"), view);
  };
  onSnapshot((snapshot) => {
    last = snapshot;
    render();
  });
  return {
    show(_panel: string, params?: Record<string, string>) {
      selected = params?.id;
      render();
    },
    hide() {},
    destroy() { mount.replaceChildren(); },
  };
}

export default {
  manifest: {
    api: 1,
    tool: "ajob",
    version: "0.4.0",
    title: "Jobs",
    panels: [{ id: "jobs", title: "Jobs" }],
  },

  async open({ workspace }): Promise<ConsoleProvider> {
    return {
      assets: { js: `export default ${panel.toString()};` },
      async snapshot({ panel }) {
        if (panel !== "jobs") return {};
        if (!workspace) return { error: "workspace" };
        try {
          // The binary waits up to 2 seconds for the workspace lock.
          const { stdout } = await run(binary, ["--workspace", workspace, "jobs"], {
            timeout: 4000, maxBuffer: 1024 * 1024, encoding: "utf8",
          });
          const { api, mode, jobs } = JSON.parse(stdout);
          if (api === 1 && Array.isArray(jobs)) return { mode, jobs };
        } catch {
          // Child process errors can include arguments, stderr and paths.
        }
        return { error: "status" };
      },
      async action() {
        return { ok: false, error: "Jobs is read-only. Use ajob to change a job." };
      },
    };
  },
} satisfies ConsolePlugin;
