/**
 * Time Usage Tracker — YouTube channel content script.
 *
 * Registered via `content_scripts` in BOTH manifests for https://www.youtube.com/*
 * and https://youtube.com/* (run_at document_idle). It reads the channel NAME from
 * the page DOM and sends {type:"yt-channel", channel, url} to background.js, which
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
 *                                  #owner-channel-name)
 *   5) last resort: the @handle from an anchor's href (no visible text anywhere)
 *
 * CLEANING: candidates that are empty, "YouTube", or a legacy UC… channel ID are
 * rejected; whitespace is collapsed; a leading "@" is stripped — so the sent value is
 * always a clean NAME (e.g. "vlogbrothers", never "@vlogbrothers" or "UCh…").
 *
 * NAVIGATION (the big fix — finding 3): YouTube switches videos via the History API
 * (history.pushState/replaceState), which fires NO popstate/hashchange. The old
 * MutationObserver disconnected after the first report and reportedUrl then blocked
 * re-sends, so every video AFTER the first never re-reported — the channel was lost
 * for the rest of the session. Now:
 *   - history.pushState/replaceState are WRAPPED → navigation detected immediately;
 *   - a ~2 s location.href poll is the safety net for navigations that bypass the
 *     wrapper (e.g. a page that captured the native function before we wrapped it);
 *   - popstate/hashchange listeners stay for back/forward + hash navigation;
 *   - reportedUrl is RESET on every URL change → the new page reports once, and the
 *     old page never re-sends (reportedUrl still blocks duplicates per exact URL);
 *     reportedUrl is stamped ONLY AFTER sendMessage resolves — a send that fails or
 *     rejects leaves it unset so a later re-check retries (E2);
 *   - the MutationObserver stays ALIVE for the page's whole lifetime (throttled) so
 *     late DOM fills on every SPA page still land — it no longer disconnects after
 *     reporting.
 * Each message carries the url it was read from, so the background can reject late
 * messages from an older video (openSeq/URL guard — finding 6).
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

  const HREF_POLL_MS = 2000; // location.href safety-net poll cadence (finding 3)

  let reportedUrl = null; // last URL whose send RESOLVED — report once per page URL
  let sendPending = false; // a send is in flight — don't duplicate while it's pending

  function report() {
    try {
      if (!/^https?:\/\/(www\.)?youtube\.com\//i.test(location.href)) return;
      if (reportedUrl === location.href) return; // already reported for this exact page
      if (sendPending) return; // a send is in flight — its .then stamps reportedUrl
      const channel = extractChannel();
      if (!channel) return; // DOM not ready yet — a later re-check will catch it
      sendPending = true;
      const href = location.href;
      // `url` rides along so the background can reject late messages read from an
      // older video (openSeq/URL guard — finding 6).
      Promise.resolve(api.runtime.sendMessage({ type: "yt-channel", channel, url: href }))
        .then(() => {
          sendPending = false;
          // E2: stamp reportedUrl ONLY AFTER the send resolves — a send that never
          // got through must stay retryable by a later re-check.
          reportedUrl = href;
        })
        .catch(() => {
          // background momentarily unavailable / rejected — reportedUrl stays unset
          // so a later re-check retries this page.
          sendPending = false;
        });
    } catch (e) {
      // sendMessage can throw synchronously when the background is unavailable —
      // leave reportedUrl unset so a later re-check retries.
      sendPending = false;
    }
  }

  // --- navigation detection (finding 3) ---------------------------------------
  // YouTube switches videos via History-API pushState/replaceState — NO popstate or
  // hashchange fires. Wrapping those methods detects navigation immediately; the href
  // poll is the safety net for navigations that bypass the wrapper.

  let lastSeenHref = location.href;

  function checkHref() {
    if (location.href !== lastSeenHref) {
      lastSeenHref = location.href;
      onNavigate();
    }
  }

  function wrapHistory() {
    try {
      const h = window.history;
      if (!h || typeof h.pushState !== "function") return;
      const origPush = h.pushState.bind(h);
      h.pushState = function () {
        const r = origPush.apply(h, arguments);
        checkHref(); // pushState changes location.href synchronously
        return r;
      };
      if (typeof h.replaceState === "function") {
        const origReplace = h.replaceState.bind(h);
        h.replaceState = function () {
          const r = origReplace.apply(h, arguments);
          checkHref();
          return r;
        };
      }
    } catch (e) {
      // wrapping unavailable → the href poll still catches navigations
    }
  }

  function onNavigate() {
    // A new URL: allow a fresh report for the next page, then re-check. The observer
    // stays alive (it no longer disconnects after reporting).
    reportedUrl = null;
    scheduleRechecks();
  }

  function scheduleRechecks() {
    // YouTube fills the owner area asynchronously; retry a couple of times so a
    // slow render still lands (each report() is guarded by reportedUrl).
    setTimeout(report, 300);
    setTimeout(report, 1200);
  }

  window.addEventListener("popstate", onNavigate);
  window.addEventListener("hashchange", onNavigate);

  // MutationObserver: stays ALIVE for the page's whole lifetime (throttled) so late
  // DOM fills on every SPA page still land — it no longer disconnects after a report.
  let observer = null;
  let observerPending = false;
  function scheduleReportFromDom() {
    if (observerPending) return;
    observerPending = true;
    setTimeout(() => {
      observerPending = false;
      report();
    }, 250);
  }
  function startObserver() {
    if (observer) return;
    observer = new MutationObserver(scheduleReportFromDom);
    observer.observe(document.documentElement, { childList: true, subtree: true, characterData: true });
  }

  // Initial pass + listeners.
  report();
  scheduleRechecks();
  wrapHistory();
  startObserver();
  setInterval(checkHref, HREF_POLL_MS); // safety-net href poll (finding 3)
})();