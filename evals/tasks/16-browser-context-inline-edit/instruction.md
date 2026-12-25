A Chromium window is open on the **Incident Triage Table** page.

Using Minde (`mindectl`) to interact with the browser page:

1. Focus the Chromium window.
2. Right-click row `INC-408` to open its custom context menu and select `Escalate to P0`.
3. Double-click the `Release Tag` cell of row `INC-408` (currently showing `TBD-408`), replace the text with `REL-2026-Q4`, and press `Enter`.
4. Click `Commit Triage`, then click `Confirm Commit` in the confirmation bar.

Wait until the status banner shows `COMMITTED: INC-408`.
