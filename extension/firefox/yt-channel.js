/**
 * Time Usage Tracker — YouTube channel content script.
 *
 * Registered via `content_scripts` in BOTH manifests for https://www.youtube.com/*
 * and https://youtube.com/* (run_at document_idle). It reads the channel NAME from
 * the page DOM and sends {type:"yt-channel", channel} to background.js, which
 * stamps data.detail + data.detail_kind="channel" on the open web event.
 *
 * WHY A CONTENT SCRIPT (not tabs.executeScript):
 *   The old one-shot executeScript read could miss the channel because YouTube is a
 *   SPA — at document_idle / tab-change time the owner-area markup may not exist yet,
 *   so the read returned nothing and the row stayed site-only "YouTube". A content
 *   script lives in the page, re-checks on SPA navigation, and retries a couple of
 *   times as the DOM fills in — it lands on real YouTube reliably.
 *
 * EXTRACTION (robust selectors, priority order):
 *   1) owner-area anchor text  (ytd-watch-metadata / #owner a[href*="/@"])
 *   2) legacy /channel/ link text  (a[href*="/channel/"])
 *   3) any @handle anchor text     (a[href*="/@"], leading "@" stripped)
 *   4) dedicated name elements     (#channel-name, ytd-channel-name, .channel-name,
 *                                   #owner-channel-name)
 *   5) last resort: the @handle from an anchor's href (no visible text anywhere)
 *
 * CLEANING: candidates that are empty, "YouTube", or a legacy UC… channel ID are
 * rejected; whitespace is collapsed; a leading "@" is stripped — so the sent value is
 * always a clean NAME (e.g. "vlogbrothers", never "@vlogbrothers" or "UCh…").
 *
 * NAVIGATION: YouTube uses the History API, so popstate/hashchange alone miss most
 * navigations. A short-lived MutationObserver plus two delayed re-checks catch SPA
 * transitions; once a channel is found for a URL it is reported once per page.
 */

"use strict";

(() => {
  const api = globalThis.browser ?? globalThis.chrome;

  // --- name cleaning + candidate selection (pure, testable) -------------------

  /** Collapse whitespace, strip a leading "@", reject empty / "YouTube" / UC… IDs. */
  function clean(raw) {
    if (!raw) return "";
    const t = String(raw).replace(/\s+/g, " ").trim().replace(/^@+/, "").trim();
    if (!t || t.toLowerCase() === "youtube") return "";
    if (/^UC[0-9A-Za-z_-]{20,}$/.test(t)) return ""; // legacy channel ID, not a name
    return t;
  }

  function text(el) {
    return el ? (el.textContent || "").trim() : "";
  }

  function q(sel) {
    try {
      return document.querySelector(sel);
    } catch (e) {
      return null;
    }
  }

  /** Extract a clean channel name from the page DOM, or "" when nothing usable. */
  function extractChannel() {
    // 1) owner-area anchors — VISIBLE NAME text wins over the href handle.
    const ownerSels = ['ytd-watch-metadata a[href*="/@"]', '#owner a[href*="/@"]'];
    for (const sel of ownerSels) {
      const t = clean(text(q(sel)));
      if (t) return t;
    }
    // 2) legacy /channel/ link — NAME text only; the UC… id in the href is never used.
    const c = q('a[href*="/channel/"]');
    if (c) {
      const ct = clean(text(c));
      if (ct) return ct;
    }
    // 3) any @handle anchor — NAME text (clean() strips a leading "@").
    const at = clean(text(q('a[href*="/@"]')));
    if (at) return at;
    // 4) dedicated channel-name elements.
    const nameSels = ["#channel-name", "ytd-channel-name", ".channel-name"];
    for (const sel of nameSels) {
      const nt = clean(text(q(sel)));
      if (nt) return nt;
    }
    // 5) #owner-channel-name.
    const ot = clean(text(q("#owner-channel-name")));
    if (ot) return ot;
    // 6) last resort: the @handle from an anchor's href — still name-like, "@" stripped.
    const hrefSels = ownerSels.concat(['a[href*="/@"]']);
    for (const sel of hrefSels) {
      const a = q(sel);
      const m = a ? /\/@([^/?#]+)/.exec(a.getAttribute("href") || "") : null;
      if (m) {
        const h = clean(m[1]);
        if (h) return h;
      }
    }
    return ""; // nothing usable → caller stays silent (background keeps URL-only)
  }

  // --- reporting --------------------------------------------------------------

  let reportedUrl = null; // last URL we successfully reported — avoids re-sending per page

  function report() {
    try {
      if (!/^https?:\/\/(www\.)?youtube\.com\//i.test(location.href)) return;
      if (reportedUrl === location.href) return; // already reported for this exact page
      const channel = extractChannel();
      if (!channel) return; // DOM not ready yet — a later re-check will catch it
      reportedUrl = location.href;
      api.runtime.sendMessage({ type: "yt-channel", channel });
    } catch (e) {
      // sendMessage can throw when the background is momentarily unavailable —
      // leave reportedUrl unset so a later re-check retries.
    }
  }

  // --- navigation + DOM-readiness listeners -----------------------------------

  function scheduleRechecks() {
    // YouTube fills the owner area asynchronously; retry a couple of times so a
    // slow render still lands (each report() is guarded by reportedUrl).
    setTimeout(report, 300);
    setTimeout(report, 1200);
  }

  function onNavigate() {
    // A new URL: allow a fresh report for the next page, then re-check.
    reportedUrl = null;
    scheduleRechecks();
    startObserver(); // restart the observer for the new page (it disconnects after reporting)
  }

  window.addEventListener("popstate", onNavigate);
  window.addEventListener("hashchange", onNavigate);

  // MutationObserver: catch History-API navigations + late DOM fills. Short-lived —
  // disconnected once a channel is reported for the current URL; restarted on navigation.
  let observer = null;
  function startObserver() {
    if (observer) return;
    observer = new MutationObserver(() => {
      report();
      if (reportedUrl === location.href && observer) {
        observer.disconnect();
        observer = null;
      }
    });
    observer.observe(document.documentElement, { childList: true, subtree: true, characterData: true });
  }

  // Initial pass + delayed re-checks (document_idle: the SPA shell is usually up).
  report();
  scheduleRechecks();
  startObserver();
})();