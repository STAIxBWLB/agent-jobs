import { execFile } from "node:child_process";
import { createHash } from "node:crypto";
import { lstat, realpath } from "node:fs/promises";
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

const matches = (shape: RegExp, value: unknown) => typeof value === "string" && shape.test(value);
const name = (value: unknown) => matches(/^[a-z0-9-]+$/, value);
// The words of the `jobs` contract of the binary in this package.
const inventories = ["aligned", "drift", "unregistered"];
const verifications = ["verified", "failed", "unknown"];
const failures = ["exited", "failed", "timed_out", "interrupted", "cooling_down"];
const outcomes = [
  ...failures, "admitted", "running", "deferred", "skipped_active", "deduplicated", "disabled",
  "not_started", "skipped_unchanged", "unknown",
];
const within = (value: unknown, low: number, high: number) =>
  value === null || (Number.isInteger(value) && (value as number) >= low && (value as number) <= high);
const instant = (value: unknown) => within(value, 0, Number.MAX_SAFE_INTEGER);
const status = (value: unknown) => within(value, -(2 ** 31), 2 ** 31 - 1);

/** The fields the panel shows and nothing else. Throws on a row it cannot show. */
function row(job: Job): Job {
  const { id, inventory, dueAt, outcome, verification, nextAt } = job;
  const words = inventories.includes(inventory) && outcomes.includes(outcome)
    && verifications.includes(verification);
  if (!name(id) || !words || !instant(dueAt) || !instant(nextAt)) throw new Error("unexpected job");
  if (job.failure === null) return { id, inventory, dueAt, outcome, verification, nextAt, failure: null };
  const { outcome: ended, exitCode, finishedAt } = job.failure;
  const success = ended === "exited" && exitCode === 0;
  if (!failures.includes(ended) || success || !status(exitCode) || !instant(finishedAt)) throw new Error("unexpected failure");
  const failure = { outcome: ended, exitCode, finishedAt };
  return { id, inventory, dueAt, outcome, verification, nextAt, failure };
}

// Keep the browser module self-contained. The host supplies snapshots and
// renders table cells as text. The panel only reads.
function panel({ mount, ui, onSnapshot }: ConsoleHost) {
  let selected: string | undefined;
  let expected: string | undefined;
  let page = 0;
  const size = 500; // The host cuts a longer table.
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
        ? "Set the workspace of ajob in Agent Suite, preview with asuite sync --tools ajob, repeat it with --apply and restart the console."
        : "In the configured workspace run ajob --workspace . doctor, with the --live and --scheduler options of the installation.";
      mount.replaceChildren(ui.empty("Job status unavailable", hint));
      return;
    }
    // The parameter only picks a row of this list.
    const all = last.jobs.filter((job: Job) => selected === undefined || job.id === selected);
    const pages = Math.max(1, Math.ceil(all.length / size));
    const at = Math.min(page, pages - 1);
    const jobs = all.slice(at * size, (at + 1) * size);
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
    const links = selected === undefined ? [] : [ui.link({ panel: "jobs" }, "All jobs")];
    const turn = (to: number, label: string) => ui.link({ panel: "jobs", params: { page: String(to + 1) } }, label);
    if (at > 0) links.push(turn(at - 1, "Previous jobs"));
    if (at + 1 < pages) links.push(turn(at + 1, "More jobs"));
    mount.replaceChildren(...links, view);
  };
  onSnapshot((snapshot) => {
    last = snapshot;
    render();
  });
  return {
    show(_panel: string, params?: Record<string, string>) {
      selected = params?.id;
      if (params?.workspaceId !== expected) {
        // The last snapshot answered a link for another workspace.
        expected = params?.workspaceId;
        last = undefined;
        mount.replaceChildren();
      }
      const wanted = Number(params?.page);
      page = Number.isSafeInteger(wanted) && wanted > 0 ? wanted - 1 : 0;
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
      async snapshot({ panel, workspaceId }) {
        if (panel !== "jobs") return {};
        if (!workspace) return { error: "workspace" };
        // A link can name the workspace it means. This console may have started with another one.
        const own = createHash("sha256").update(workspace).digest("hex");
        if (workspaceId !== undefined && workspaceId !== own) return { error: "workspace" };
        try {
          // Neither may have become a link to something else since the console opened this.
          if (await realpath(workspace) !== workspace) return { error: "workspace" };
          if (!(await lstat(binary)).isFile()) return { error: "status" };
          // The console expects a snapshot in 5 seconds. The binary waits up to 2 of them for the
          // workspace lock and ends its scheduler queries after 3, so none is left behind. Until
          // the next poll the panel then shows the hint. One job takes about 250 bytes, so 1 MiB holds about 4000 jobs.
          const { stdout } = await run(binary, ["--workspace", workspace, "jobs"], {
            timeout: 4000, maxBuffer: 1024 * 1024, encoding: "utf8",
          });
          const { api, mode, jobs } = JSON.parse(stdout);
          if (api === 1 && [null, "live", "simulated"].includes(mode)) return { mode, jobs: jobs.map(row) };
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
