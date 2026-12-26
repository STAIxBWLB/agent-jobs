import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { copyFileSync, mkdirSync, mkdtempSync, realpathSync, renameSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

// AJOB_PACKAGE tests an unpacked archive instead of the debug build.
const unpacked = process.env.AJOB_PACKAGE;
const built = unpacked
  ? resolve(unpacked, "ajob")
  : resolve(process.env.CARGO_TARGET_DIR ?? "target", "debug/ajob");
const source = unpacked ? resolve(unpacked, "console/plugin.ts") : resolve("console/plugin.ts");

test("the packaged panel shows the jobs of the workspace the console passes", async () => {
  const dir = realpathSync(mkdtempSync(join(tmpdir(), "ajob-panel-")));
  try {
    const binary = join(dir, "ajob");
    const root = join(dir, "synthetic workspace");
    mkdirSync(join(root, ".ajob"), { recursive: true });
    copyFileSync(built, binary);
    const run = (...args: string[]) => {
      const out = spawnSync(binary, ["--workspace", root, "--json", ...args], {
        encoding: "utf8", env: { HOME: join(dir, "home"), PATH: "/usr/bin:/bin" },
      });
      return JSON.parse(out.stdout);
    };
    const manifest = run("manifest");
    const module = join(dir, manifest.consolePlugin.path);
    mkdirSync(join(dir, "console"));
    copyFileSync(source, module);
    const plugin = (await import(module)).default;
    expect(plugin.manifest).toEqual({
      api: manifest.consolePlugin.api, tool: "ajob", version: manifest.version,
      title: "Jobs", panels: [{ id: "jobs", title: "Jobs" }],
    });

    writeFileSync(join(root, ".ajob/scheduler.json"), '{"units":[]}');
    writeFileSync(join(root, ".ajob/jobs.toml"), ["first", "second"].map((id) => `
[[jobs]]
id = "${id}"
title = "SYNTHETIC_SECRET"
program = { command = "/bin/sh", args = ["-c", "test -e ${id}-ok"] }
schedule = { hour = 1, minute = 2 }
logs = { dir = "logs" }
`).join("").replace(/^/, "schema = 2\n"));
    expect(run("install", "--confirm", run("install").fingerprint).applied).toBe(true);
    writeFileSync(join(root, "second-ok"), "");
    run("run", "first");
    run("run", "second");

    const context = { home: dir, log() { throw new Error("unexpected log"); } };
    const request = { panel: "jobs", after: 0, id: "--help", workspace: dir };
    // Without a workspace nothing in the request can name one.
    const without = await plugin.open(context);
    expect(await without.snapshot(request)).toEqual({ error: "workspace" });
    const provider = await plugin.open({ ...context, workspace: root });
    expect(await provider.snapshot({ panel: "inbox", after: 0 })).toEqual({});
    expect((await provider.action({ action: "run" })).ok).toBe(false);
    const data = await provider.snapshot(request);
    expect(data.mode).toBe("simulated");
    expect(data.jobs.map((job: { id: string }) => job.id)).toEqual(["first", "second"]);
    expect(data.jobs[0].failure).toMatchObject({ outcome: "exited", exitCode: 1 });
    expect(data.jobs[1].failure).toBeNull();
    expect(JSON.stringify(data)).not.toMatch(/SYNTHETIC|synthetic|bin\/sh/);

    // A link names its workspace by digest, and only that workspace answers it.
    const digest = (path: string) => createHash("sha256").update(path).digest("hex");
    expect(await provider.snapshot({ ...request, workspaceId: digest(root) })).toEqual(data);
    for (const workspaceId of [digest(dir), root, "", 1]) {
      expect(await provider.snapshot({ ...request, workspaceId })).toEqual({ error: "workspace" });
    }

    // Evaluate the actual browser module with the four host methods it uses.
    const code = Buffer.from(provider.assets.js).toString("base64");
    const render = (await import("data:text/javascript;base64," + code)).default;
    let view: any[] = [];
    let publish!: (snapshot: unknown) => void;
    const panel = render({
      mount: { replaceChildren(...values: unknown[]) { view = values; } },
      ui: {
        table: (value: unknown) => value,
        empty: (title: string, hint: string) => ({ title, hint }),
        link: (to: unknown, text: string) => ({ to, text }),
      },
      onSnapshot(callback: typeof publish) { publish = callback; },
    });
    panel.show("jobs", {});
    publish(data);
    expect(view).toHaveLength(1);
    expect(view[0].rows).toHaveLength(2);
    expect(view[0].rows[0]).toMatchObject({ id: "first", inventory: "aligned", outcome: "unknown" });
    expect(view[0].rows[0].next).toMatch(/^\d{4}-\d\d-\d\d \d\d:\d\d$/);
    expect(view[0].rows[0].failure).toMatch(/^exited with code 1, \d{4}-/);
    expect(view[0].rows[1].failure).toBe("None");
    expect(Object.keys(view[0].rows[0])).toEqual(view[0].columns.map((c: { key: string }) => c.key));
    // A link from another program opens the panel at one job.
    panel.show("jobs", { id: "second" });
    expect(view[0]).toEqual({ to: { panel: "jobs" }, text: "All jobs" });
    expect(view[1].rows.map((row: { id: string }) => row.id)).toEqual(["second"]);
    panel.show("jobs", { id: "../gone" });
    expect(view[1].title).toBe("Job not found");
    expect(JSON.stringify(view)).not.toContain("gone");
    // A link for another workspace does not show the jobs of the last snapshot.
    panel.show("jobs", { id: "second", workspaceId: digest(dir) });
    expect(view).toEqual([]);
    panel.show("jobs", {});
    publish(data);
    expect(view[0].rows).toHaveLength(2);

    // The host cuts a table after 500 rows.
    const many = Array.from({ length: 1001 }, (_, n) => ({ ...data.jobs[1], id: `job-${n}` }));
    publish({ mode: "live", jobs: many });
    expect(view.map((part) => part.text)).toEqual(["More jobs", undefined]);
    panel.show("jobs", view[0].to.params);
    expect(view.map((part) => part.text)).toEqual(["Previous jobs", "More jobs", undefined]);
    expect(view[2].rows[0].id).toBe("job-500");
    panel.show("jobs", view[1].to.params);
    expect(view[1].rows.map((row: { id: string }) => row.id)).toEqual(["job-1000"]);
    panel.show("jobs", { page: "-3" });
    expect(view[1].rows[0].id).toBe("job-0");
    publish(data);
    panel.show("jobs", {});

    // A success removes the failure.
    writeFileSync(join(root, "first-ok"), "");
    run("run", "first");
    expect((await provider.snapshot(request)).jobs[0].failure).toBeNull();

    const never = join(dir, "never used");
    mkdirSync(never);
    const none = await (await plugin.open({ ...context, workspace: never })).snapshot(request);
    expect(none).toEqual({ mode: null, jobs: [] });
    publish(none);
    expect(view[0].title).toBe("No jobs");

    // Every failure gives a fixed hint without a path, an argument or an error text.
    const missing = await plugin.open({ ...context, workspace: join(dir, "missing") });
    expect(await missing.snapshot(request)).toEqual({ error: "status" });
    writeFileSync(join(root, ".ajob/state.json"), "SYNTHETIC_SECRET");
    writeFileSync(join(root, ".ajob/scheduler.json"), "SYNTHETIC_SECRET");
    const failed = await provider.snapshot(request);
    expect(failed).toEqual({ error: "status" });
    publish(failed);
    expect(view[0].hint).toContain("ajob --workspace . doctor");
    publish({ error: "workspace" });
    expect(view[0].hint).toContain("asuite sync --tools ajob, repeat it with --apply");
    panel.hide();
    panel.destroy();
    expect(view).toEqual([]);

    // Output of a faulty binary: only complete rows, and only the fields of the panel.
    const print = (value: unknown) => {
      rmSync(binary, { force: true });
      writeFileSync(binary, `#!/bin/sh\ncat <<'JSON'\n${JSON.stringify(value)}\nJSON\n`, { mode: 0o755 });
    };
    const job = data.jobs[0];
    print({ api: 1, mode: "live", jobs: [{ ...job, title: "SYNTHETIC_SECRET", failure: { ...job.failure, log: "x" } }] });
    expect(await provider.snapshot(request)).toEqual({ mode: "live", jobs: [job] });
    for (const bad of [
      { api: 2, mode: "live", jobs: [] }, { api: 1, mode: "other", jobs: [] }, { api: 1, mode: "live" },
      { api: 1, mode: "live", jobs: [{}] }, { api: 1, mode: "live", jobs: [null] },
      { api: 1, mode: "live", jobs: [{ ...job, dueAt: "soon" }] },
      { api: 1, mode: "live", jobs: [{ ...job, failure: { outcome: "exited" } }] },
      ...["id", "inventory", "outcome", "verification"].map((key) => (
        { api: 1, mode: "live", jobs: [{ ...job, [key]: "/synthetic/path" }] }
      )),
      // Words, but none of the contract.
      ...[{ inventory: "broken" }, { outcome: "permission_denied" }, { verification: "err" },
        { failure: { ...job.failure, outcome: "running" } },
        // Values that no run has.
        { failure: { ...job.failure, exitCode: 0 } }, { failure: { ...job.failure, exitCode: 2 ** 31 } },
        { failure: { ...job.failure, finishedAt: -1 } }, { dueAt: -1 }, { nextAt: 1.5 }].map((change) => (
        { api: 1, mode: "live", jobs: [{ ...job, ...change }] }
      )),
      { api: 1, mode: "live", jobs: [{ ...job, failure: { ...job.failure, outcome: "synthetic error" } }] },
    ]) {
      print(bad);
      expect(await provider.snapshot(request)).toEqual({ error: "status" });
    }

    // A path that became a link is not followed.
    print({ api: 1, mode: "live", jobs: [] });
    const moved = join(dir, "moved");
    renameSync(root, moved);
    symlinkSync(moved, root);
    expect(await provider.snapshot(request)).toEqual({ error: "workspace" });
    rmSync(root);
    renameSync(moved, root);
    renameSync(binary, moved);
    symlinkSync(moved, binary);
    expect(await provider.snapshot(request)).toEqual({ error: "status" });
    rmSync(binary);
    expect(await provider.snapshot(request)).toEqual({ error: "status" });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}, 30_000);
