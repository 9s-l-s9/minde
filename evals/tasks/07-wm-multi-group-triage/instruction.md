You are running inside an isolated Minde Wayland session with 5 terminal windows across groups I, II, and III.

Complete all four steps using `mindectl`:

1. Read the values shown inside the two ledger terminals:
   - `ledger-a` (displays `AMOUNT` and `CODE` prefix)
   - `ledger-b` (displays `AMOUNT` and `CODE` suffix)
   Compute `TOTAL = AMOUNT(ledger-a) + AMOUNT(ledger-b)` and `COMBINED_CODE = <ledger-a CODE>-<ledger-b CODE>`.
2. Close ONLY the window titled `stale-alert`. Do NOT close `active-alert` or any other window.
3. Move both `ledger-a` and `ledger-b` to group `II` and tile them side-by-side on group `II` with `ledger-a` on the left, `ledger-b` on the right, and the right side larger (1/3 left, 2/3 right).
4. Focus `summary-input` (keep it in group `I`), type `<TOTAL> <COMBINED_CODE>`, and press Return.

Do not inspect files outside your working directory to cheat; read the terminal contents through Minde.
