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
 * EXTRACTION (verified against the REAL youtube.com /watch DOM — tiers below
 * were probed live on 2026-12-16; priority order):
 *   1) name-element INNER anchor/name string
 *      (ytd-channel-name / #channel-name → their <a> or yt-formatted-string).
 *      On the real page the avatar anchor and the "Videos"/"About" tab links live
 *      OUTSIDE ytd-channel-name, and the hidden tooltip duplicate is NOT inside
 *      the anchor — so this yields the exact NAME ("Rick Astley", "jawed").
 *   2) owner-area @ anchors, ITERATED (#owner / ytd-watch-metadata / document-wide
 *      a[href*="/@"]): the first anchor is the avatar (EMPTY text) — iterate and
 *      take the first with usable text; the subscriber-count suffix
 *      ("Rick Astley 4.57m subscribers") is stripped in clean().
 *   3) legacy /channel/ link NAME text, ITERATED — tab links ("Videos", "About")
 *      are rejected by clean() (this was the old bug: on @handle-style channels
 *      the FIRST /channel/ link is the "Videos" tab → dashboard showed
 *      "YouTube — Videos").
 *   4) dedicated name elements (#owner-channel-name, #channel-name, ytd-channel-name,
 *      .channel-name) whole text — last resort (textContent can carry the hidden
 *      tooltip duplicate; an exact doubled phrase is collapsed in clean()).
 *   5) last resort: the @handle from an anchor's href (no visible text anywhere).
 *
 * CLEANING (the gate): candidates that are empty, "YouTube", a legacy UC… channel
 * ID, generic tab/site labels ("Videos", "About", "Home", "Live", …), "@"/"-leading
 * junk, or an exact doubled phrase are rejected; whitespace is collapsed; a leading
 * "@" and a trailing subscriber count are stripped — so the sent value is always a
 * clean NAME (e.g. "vlogbrothers", never "@vlogbrothers", "UCh…", or "Videos").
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

  // Generic channel-tab / site-family labels that are NEVER a channel name.
  // Verified junk on the real /watch DOM: the "Videos" and "About" tab links
  // (a[href*="/channel/…/videos"]) were the source of the "YouTube — Videos" row.
  const GENERIC_LABELS = new Set([
    "videos", "video", "about", "home", "live", "playlists", "playlist",
    "subscriptions", "subscription", "history", "watch later", "watchlater",
    "your videos", "youtube", "youtube music", "music youtube",
    "subscribe", "subscribed", "sign in", "signin", "music",
  ]);

  /** Collapse whitespace, strip a leading "@", strip a subscriber-count suffix,
   *  collapse an exact doubled phrase, reject empty / generic-label / "YouTube" /
   *  UC… IDs / "@"-or "/"-leading junk. Returns "" when nothing usable. */
  function clean(raw) {
    if (!raw) return "";
    let t = String(raw).replace(/\s+/g, " ").trim().replace(/^@+/, "").trim();
    if (!t || t.toLowerCase() === "youtube") return "";
    if (/^UC[0-9A-Za-z_-]{20,}$/.test(t)) return ""; // legacy channel ID, not a name
    // Owner-area anchors carry the subscriber count ("Rick Astley 4.57m subscribers").
    t = t.replace(/\s+[\d.,]+\s*[kKmMbB]?\s*subscribers$/i, "").trim();
    if (!t) return "";
    // Share-widget junk ("/ @analogshiftofficial") — never a name.
    if (t.includes("@") || t.startsWith("/")) return "";
    // Hidden-tooltip duplicate inside name elements ("jawed jawed") — collapse.
    const words = t.split(" ");
    if (words.length % 2 === 0) {
      const half = words.length / 2;
      const first = words.slice(0, half).join(" ").toLowerCase();
      if (first === words.slice(half).join(" ").toLowerCase()) {
        t = words.slice(0, half).join(" ");
      }
    }
    if (GENERIC_LABELS.has(t.toLowerCase())) return "";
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

  function qAll(sel) {
    try {
      return Array.from(document.querySelectorAll(sel));
    } catch (e) {
      return [];
    }
  }

  /** First anchor across the given selectors whose cleaned text is usable —
   *  iteration matters: the first #owner @ anchor is the EMPTY avatar anchor. */
  function firstAnchorName(sels) {
    for (const sel of sels) {
      for (const a of qAll(sel)) {
        const t = clean(text(a));
        if (t) return t;
      }
    }
    return "";
  }

  /** Extract a clean channel name from the page DOM, or "" when nothing usable. */
  function extractChannel() {
    // 1) name-element INNER anchor / name string — the exact NAME. The avatar
    //    anchor and the "Videos"/"About" tab links live outside ytd-channel-name,
    //    and the hidden tooltip duplicate is not inside the anchor.
    let t = firstAnchorName([
      'ytd-channel-name a[href*="/@"]',
      "#channel-name a",
      "ytd-channel-name yt-formatted-string",
      "#channel-name yt-formatted-string",
    ]);
    if (t) return t;
    // 2) owner-area @ anchors (iterated — skip the empty avatar; subscriber
    //    count stripped in clean()).
    t = firstAnchorName(['#owner a[href*="/@"]', 'ytd-watch-metadata a[href*="/@"]', 'a[href*="/@"]']);
    if (t) return t;
    // 3) legacy /channel/ link NAME text (iterated — "Videos"/"About" rejected).
    for (const a of qAll('a[href*="/channel/"]')) {
      const ct = clean(text(a));
      if (ct) return ct;
    }
    // 4) dedicated name elements — whole text, last resort.
    for (const sel of ["#owner-channel-name", "#channel-name", "ytd-channel-name", ".channel-name"]) {
      const nt = clean(text(q(sel)));
      if (nt) return nt;
    }
    // 5) last resort: the @handle from an anchor's href — still name-like.
    const hrefSels = [
      'ytd-channel-name a[href*="/@"]',
      "#channel-name a",
      '#owner a[href*="/@"]',
      'ytd-watch-metadata a[href*="/@"]',
      'a[href*="/@"]',
    ];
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