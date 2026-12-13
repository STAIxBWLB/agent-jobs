# Review

- Check behavior against the issue and its acceptance criteria. Trace failure, retry and recovery paths, including concurrent calls. Check that diagnostics explain how to recover.
- Check trust boundaries, secret exposure, file ownership and unintended scheduler changes. Verify that tests stay inside disposable workspaces.
- For agent instructions, flag conflicting rules or missing triggers.
- Report correctness, safety and contract failures as Important with a location and reproducer. Limit optional nits to three. Skip generated files and formatting enforced by CI.
