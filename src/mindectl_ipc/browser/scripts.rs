// SPDX-License-Identifier: GPL-3.0-or-later
//! Page scripts shared by CDP and Marionette.
pub const ELEMENT: &str = r##"
(() => {
    const matches = document.querySelectorAll(SELECTOR);
    if (matches.length !== 1) return {error: matches.length ? "ambiguous" : "not-found"};
    const element = matches[0];
    BODY
})()
"##;
pub const FIND: &str = r##"
    const r = element.getBoundingClientRect();
    if (document.visibilityState !== "visible" || window.visualViewport?.scale !== 1)
        return {error: "viewport-unavailable"};
    const {width, height} = window.visualViewport;
    const x = Math.max(0, r.left), y = Math.max(0, r.top);
    const w = Math.min(width, r.right) - x, h = Math.min(height, r.bottom) - y;
    if (w <= 0 || h <= 0 || !element.contains(document.elementFromPoint(x + w/2, y + h/2)))
        return {value: {bounds: null}};
    VIEWPORT
    return {value: {bounds: {x: left + x * zoom, y: top + y * zoom,
                             width: w * zoom, height: h * zoom, space: "window"}}};
"##;
pub const FIND_ALL: &str = r##"
(() => {
    if (document.visibilityState !== "visible" || window.visualViewport?.scale !== 1)
        return {error: "viewport-unavailable"};
    VIEWPORT
    const list = document.querySelectorAll(SELECTOR);
    const total = list.length;
    const limit = 50;
    const {width, height} = window.visualViewport;
    const clip = s => {
        const t = String(s || "").replace(/\s+/g, " ").trim();
        return t ? t.slice(0, 80) : null;
    };
    const attr = (el, k) => {
        const v = el.getAttribute(k);
        return v === null || v === "" ? null : String(v).slice(0, 80);
    };
    const matches = [];
    for (let i = 0; i < total && i < limit; i++) {
        const element = list[i];
        const r = element.getBoundingClientRect();
        const x = Math.max(0, r.left), y = Math.max(0, r.top);
        const w = Math.min(width, r.right) - x, h = Math.min(height, r.bottom) - y;
        let bounds = null;
        if (w > 0 && h > 0 && element.contains(document.elementFromPoint(x + w/2, y + h/2))) {
            bounds = {x: left + x * zoom, y: top + y * zoom,
                      width: w * zoom, height: h * zoom, space: "window"};
        }
        const label = attr(element, "aria-label")
            || attr(element, "placeholder")
            || ((element instanceof HTMLButtonElement || element instanceof HTMLAnchorElement)
                && !element.isContentEditable
                && !element.querySelector("input,textarea,select,[contenteditable]")
                ? clip(element.innerText) : null);
        matches.push({
            tag: String(element.tagName || "").toLowerCase(),
            id: attr(element, "id"),
            name: attr(element, "name"),
            type: attr(element, "type"),
            role: attr(element, "role"),
            label,
            disabled: Boolean(element.matches?.(":disabled")),
            bounds
        });
    }
    return {value: {matches, total, truncated: total > limit}};
})()
"##;
pub const CDP_VIEWPORT: &str = r##"
    const zoom = ZOOM;
    const border = Math.max(0, (outerWidth - innerWidth * zoom) / 2);
    const left = border, top = Math.max(0, outerHeight - innerHeight * zoom - border);
    // CDP exposes frame sizes but not the absolute origin of a docked pane.
    if (border > 12 || top > 220) return {error: "viewport-unavailable"};
"##;
pub const GECKO_VIEWPORT: &str = r##"
    const frame = FRAME;
    const zoom = frame.width / outerWidth;
    const left = mozInnerScreenX * zoom - frame.x, top = mozInnerScreenY * zoom - frame.y;
    if (!(zoom > 0) ||
        (Math.abs(left) < 0.5 && Math.abs(top) < 0.5 &&
         (outerWidth !== innerWidth || outerHeight !== innerHeight)))
        return {error: "viewport-unavailable"};
"##;
pub const CLICK: &str = r##"
    if (element.matches(":disabled")) return {error: "disabled"};
    if (element instanceof HTMLInputElement && element.type === "file")
        return {error: "unsupported-action", message: "Use mindectl browser upload --selector ... --file PATH for file inputs"};
    if (typeof element.click !== "function") return {error: "unsupported-action"};
    element.click();
    return {value: true};
"##;
pub const FILL: &str = r##"
    if (element.matches(":disabled") || element.readOnly) return {error: "disabled"};
    if (element instanceof HTMLSelectElement) {
        const opts = Array.from(element.options);
        const match = opts.find(o => !o.disabled && (o.value === VALUE || o.textContent.trim() === VALUE));
        if (!match) return {error: "option-not-found", message: "No matching option in select element"};
        element.value = match.value;
    } else if (element.isContentEditable) {
        element.textContent = VALUE;
    } else if (element instanceof HTMLTextAreaElement || element instanceof HTMLInputElement) {
        if (element instanceof HTMLInputElement &&
            !["text", "url", "search", "tel", "email", "password", "number"].includes(element.type))
            return {error: "unsupported-action"};
        const proto = element instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype :
                                                               HTMLInputElement.prototype;
        Object.getOwnPropertyDescriptor(proto, "value").set.call(element, VALUE);
    } else {
        return {error: "unsupported-action"};
    }
    element.dispatchEvent(new Event("input", {bubbles: true}));
    element.dispatchEvent(new Event("change", {bubbles: true}));
    return {value: true};
"##;
