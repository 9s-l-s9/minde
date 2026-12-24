An isolated Chromium browser window is open to a local synthetic Release Portal web application.

Complete the 3-step release promotion workflow through the browser using `mindectl` (do not submit directly via curl or edit server files):

1. **Build Table & Async Inspect:** Filter or scan the build table to find the single build matching `arch = x86_64`, `status = ready`, and `signed = yes`. Click its `Inspect` button, wait for the details drawer to finish loading, note its `Artifact ID`, `SHA Prefix`, and `Approver Code`, and click `Promote Build`.
2. **Release Form (conditional fields & replacement):**
   - Enter the inspected `Artifact ID` and `SHA Prefix`.
   - Replace the pre-filled placeholder value in `Ticket ID` completely with `REL-409` (do not append to the placeholder).
   - Select `staging` in the `Channel` dropdown. This reveals the staging fields.
   - Enter the inspected `Approver Code`.
   - Attach `release-notes.txt` from your current working directory to the file upload input.
   - Check the rollback confirmation checkbox and click `Publish Release`.
3. **Confirmation Modal:** In the confirmation modal, type `PUBLISH` into the confirmation input to enable the final button, then click `Confirm Publish` and wait for the accepted confirmation banner.
