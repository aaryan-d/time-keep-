/**
 * Time Usage Tracker — YouTube channel + media-playback content script.
 *
 * Registered via `content_scripts` in BOTH manifests for https://www.youtube.com/*
 * and https://youtube.com/* (run_at document_idle). It reads the channel NAME from
 * the page and sends {type:"yt-channel", channel, url} to background.js, which
 * stamps data.detail + data.detail_kind="channel" on the open web event for that tab.
 *
 * TIER 2 — MEDIA PLAYBACK (aw-watcher-media): the script ALSO watches the page's
 * <video> element and sends {type:"yt-media", event, title, url} on play / pause /
 * ended / loadedmetadata, where `title` is the VIDEO's own title (ytInitialData
 * videoPrimaryInfoRenderer.title.runs, freshness-gated; document.title fallback).
 * background.js opens / updates / closes the tab's MEDIA session with these
 * transitions + the rich title (the audible-discovery Tier 1 can lag the playback
 * start and cannot tell a pause from a continue). See the Tier 2 section below.
 *
 * WHY A CONTENT SCRIPT (not tabs.executeScript):
 *   The old one-shot executeScript read could miss the channel because YouTube is a
 *   SPA — at document_idle / tab-change time the owner-area markup may not exist yet,
 *   so the read returned nothing and the row stayed site-only "YouTube". A content
 *   script lives in the page, re-checks on SPA navigation, and retries as the page
 *   fills in — it lands on real YouTube reliably.
 *
 * SOURCE TIERS (probed LIVE on real youtube.com /watch pages, 2026-12-16;
 * owner-only restriction added 2026-12-17 — see WRONG-CHANNEL BUG below):
 *   0) ytInitialData — PRIMARY (read-only: no network calls, no hooks, no mutation):
 *        contents.twoColumnWatchNextResults.results.results.contents[]
 *          .videoSecondaryInfoRenderer.owner.videoOwnerRenderer.title.runs[].text
 *      → the VIDEO'S OWN OWNER channel NAME ("Rick Astley", "xQc"). This renderer
 *      is the primary video's owner card — the sidebar/related rail lives under
 *      secondaryResults and live chat under its own renderer, so neither can
 *      supply a name through this path. Verified facts on the real page:
 *        - /watch ytInitialData has NO top-level channelMetadataRenderer / videoDetails
 *          (channelMetadataRenderer.title lives under `metadata` on CHANNEL pages such
 *          as /@RickAstleyYT — NOT on /watch; videoPrimaryInfoRenderer.title.runs is
 *          the VIDEO title; document.title is "<video title> - YouTube";
 *          window.ytPlayerResponse is undefined).
 *        - the subscriber count is a SEPARATE field (subscriberCountText
 *          "4.57m subscribers") and the canonical handle rides in
 *          navigationEndpoint…commandMetadata.webCommandMetadata.url ("/@RickAstleyYT").
 *      FRESHNESS GATE (verified on SPA navigation — see below): window.ytInitialData
 *      is NOT updated on watch→watch SPA navigation, so this tier is used ONLY when
 *      currentVideoEndpoint.watchEndpoint.videoId === the current URL's v= param.
 *   1) name-element INNER anchor/name string
 *      (ytd-channel-name / #channel-name → their <a> or yt-formatted-string).
 *      On the real page the avatar anchor and the "Videos"/"About" tab links live
 *      OUTSIDE ytd-channel-name, and the hidden tooltip duplicate is NOT inside the
 *      anchor — so this yields the exact NAME ("Rick Astley", "jawed").
 *   2) owner-CARD @ anchors, ITERATED (ytd-video-owner-renderer / #owner /
 *      ytd-watch-metadata — all owner-area containers): the first anchor is the
 *      avatar (EMPTY text) — iterate and take the first with usable text; the
 *      subscriber-count suffix is stripped.
 *   3) legacy /channel/ link NAME text WITHIN the owner containers, ITERATED —
 *      tab links ("Videos", "About") are rejected by clean().
 *   4) dedicated owner name elements (#owner-channel-name, #channel-name,
 *      ytd-channel-name) whole text — last resort (doubled phrase collapsed).
 *   5) the @handle from an OWNER-scoped anchor's href (no visible text anywhere).
 *   6) the ytInitialData canonical handle (webCommandMetadata.url) — final last
 *      resort when the DOM has no owner @ anchor at all (freshness-gated like tier 0).
 *
 * WRONG-CHANNEL BUG — OWNER ONLY, NEVER SIDEBAR/RELATED/CHAT (verified 2026-12-17):
 *   a user page showed an xQc video but the tracker stamped a SIDEBAR channel
 *   ("Remcosoys Perspective"). The only code paths that could read outside the
 *   video's owner area were the old DOCUMENT-WIDE fallbacks (tier 2's bare
 *   a[href*="/@"] and tier 3's bare a[href*="/channel/"] scans): on a real
 *   /watch page those match sidebar/related/live-chat anchors (chat user chips
 *   link to /@handles, related cards and merchandising shelves carry channel
 *   links), and the first usable one won whenever the owner area was empty or
 *   unrendered. FIX: every DOM tier is now OWNER-SCOPED (ytd-video-owner-renderer,
 *   #owner, ytd-watch-metadata, ytd-channel-name, #channel-name, #owner-channel-name);
 *   document-wide scans are REMOVED — a page whose owner area yields nothing stays
 *   URL-only (later re-checks retry) instead of leaking a sidebar channel. The
 *   primary tier (ytInitialData videoSecondaryInfoRenderer owner) is inherently
 *   owner-only, and for LIVE streams the video owner is reported (the live chat
 *   / sidebar can never supply it). The background's executeScript fallback read
 *   (YT_FALLBACK_READ_CODE) mirrors this restriction exactly.
 *
 * CLEANING (the gate): candidates that are empty, "YouTube", a legacy UC… channel
 * ID, generic tab/site labels ("Videos", "About", "Home", "Live", …), "@"/"-leading
 * junk, or an exact doubled phrase are rejected; whitespace is collapsed; a leading
 * "@" and a trailing subscriber count are stripped — so the sent value is always a
 * clean NAME (e.g. "vlogbrothers", never "@vlogbrothers", "UCh…", or "Videos").
 *
 * NAVIGATION + STALE-OWNER GUARD (the correctness fix — verified live):
 *   YouTube switches videos via the History API (pushState/replaceState), which
 *   fires NO popstate/hashchange. WRAPPING those methods detects navigation
 *   immediately; a ~2 s location.href poll is the safety net for navigations that
 *   bypass the wrapper; popstate/hashchange listeners stay for back/forward + hash.
 *
 *   THE STALE-DOM PROBLEM (verified by clicking a CROSS-CHANNEL related video):
 *   after the URL changes, YouTube keeps showing the OLD video's owner area for
 *   ~0.6–0.9 s while it fetches the new video's data via XHR, and window.ytInitialData
 *   stays FROZEN (same object ref, old owner title + old currentVideoEndpoint.videoId)
 *   for the whole SPA session — it is never replaced on watch→watch navigation. So:
 *   - ytInitialData is trusted only when its videoId matches the URL's v= (tier 0
 *     gate); a stale ytInitialData can never supply the channel.
 *   - after a URL change, the DOM tiers are trusted only once the page has
 *     RE-RENDERED for the new URL: document.title changed vs the snapshot taken at
 *     the URL change (pushState is synchronous with the click, so the snapshot is
 *     pre-render), or vs the last reported title, or the owner name changed vs the
 *     last reported channel. A stale owner area can therefore NEVER be stamped onto
 *     the new video.
 *   - window.ytInitialData ref-change is also detected (href-poll safety net) and
 *     re-evaluated, in case some navigation ever replaces it.
 *
 *   reportedUrl is RESET on every URL change → the new page reports once; the old
 *   page never re-sends (reportedUrl blocks duplicates per exact URL). reportedUrl
 *   is stamped ONLY AFTER sendMessage resolves — a send that fails or rejects leaves
 *   it unset so a later re-check retries. The MutationObserver stays ALIVE for the
 *   page's whole lifetime (throttled) so late DOM fills on every SPA page still land.
 *   Each message carries the url it was read from, so the background can reject late
 *   messages from an older video (openSeq/URL guard). The background holds the page's
 *   FIRST event ≤2.5 s (DETAIL_EXTRACT_TIMEOUT_MS) so detail lands merge-safe.
 *
 *   OBSERVABILITY + MESSAGE-INDEPENDENT HANDOFF (attach must work even when
 *   runtime.sendMessage fails — the Librewolf case — and be diagnosable on the
 *   user's machine):
 *   - every extraction attempt logs via console.debug and stores
 *     {url, channel, error, ts} in storage.local `yt_debug` (rendered by popup.js);
 *   - the extracted channel is ALSO written to storage.local `yt_channel` as
 *     {url, channel, detail_kind, ts} — the background reads it (at openPage, on its
 *     ~10 s pass and on the 60 s alarm) and attaches detail when its url matches the
 *     open page, so attachment no longer depends on message passing;
 *   - on /watch pages the script re-checks at ~1 s / 3 s / 8 s (added to the
 *     300/1200/2000 ms passes) so a lost first message still attaches later.
 *     Per-URL dedupe (reportedUrl) keeps the re-checks from spamming.
 */

"use strict";

(() => {
  const api = globalThis.browser ?? globalThis.chrome;

  // --- ytInitialData: the PRIMARY channel source (verified on real /watch) ----

  /** Clean {title, canonical} owner record from ytInitialData, or null.
   *  Path: contents.twoColumnWatchNextResults.results.results.contents[]
   *        → videoSecondaryInfoRenderer.owner.videoOwnerRenderer.{title, navigationEndpoint}. */
  function ytInitialDataOwner() {
    const d = (typeof window !== "undefined" && window.ytInitialData) || null;
    if (!d) return null;
    try {
      const twoCol = d.contents && d.contents.twoColumnWatchNextResults;
      const results = twoCol && twoCol.results && twoCol.results.results && twoCol.results.results.contents;
      if (!Array.isArray(results)) return null;
      for (const item of results) {
        const vsi = item && item.videoSecondaryInfoRenderer;
        const owner = vsi && vsi.owner;
        const vor = owner && owner.videoOwnerRenderer;
        if (!vor || !vor.title) continue;
        const title = vor.title.runs
          ? vor.title.runs.map((r) => (r && r.text) || "").join("")
          : (vor.title.simpleText || "");
        const canonical = (vor.navigationEndpoint && vor.navigationEndpoint.commandMetadata &&
          vor.navigationEndpoint.commandMetadata.webCommandMetadata &&
          vor.navigationEndpoint.commandMetadata.webCommandMetadata.url) || "";
        return { title: String(title || ""), canonical: String(canonical || "") };
      }
    } catch (e) {
      // malformed initial data → fall through to the DOM tiers
    }
    return null;
  }

  /** Freshness gate: ytInitialData describes the CURRENT video only when its
   *  currentVideoEndpoint.watchEndpoint.videoId equals the URL's v= param.
   *  Verified: on watch→watch SPA navigation the object is frozen (same ref, stale
   *  videoId), so a stale ytInitialData must never supply the channel. Non-/watch
   *  pages carry no v= → nothing to gate against → treated fresh (the owner renderer
   *  won't exist there anyway, and the background only stamps /watch pages). */
  function ytFreshForUrl(href) {
    const d = (typeof window !== "undefined" && window.ytInitialData) || null;
    if (!d) return false;
    let urlV = null;
    try {
      urlV = new URL(href).searchParams.get("v");
    } catch (e) {
      return false;
    }
    if (!urlV) return true; // no v= to gate against
    const vid = d.currentVideoEndpoint && d.currentVideoEndpoint.watchEndpoint &&
      d.currentVideoEndpoint.watchEndpoint.videoId;
    return !!vid && vid === urlV;
  }

  // --- video title (Tier 2 media enrichment) ----------------------------------
  // The MEDIA playback session wants the VIDEO's own title (not the channel). Same
  // freshness-gated tiering style as the channel: ytInitialData PRIMARY
  // (videoPrimaryInfoRenderer.title.runs — the video's title, freshness-gated to the
  // URL's v= because ytInitialData is frozen across SPA navigation), then the
  // document.title fallback (" <video title> - YouTube" → strip the " - YouTube"
  // suffix). Returns "" when nothing usable is found.
  function ytInitialDataVideoTitle() {
    const d = (typeof window !== "undefined" && window.ytInitialData) || null;
    if (!d) return null;
    try {
      const twoCol = d.contents && d.contents.twoColumnWatchNextResults;
      const results = twoCol && twoCol.results && twoCol.results.results && twoCol.results.results.contents;
      if (!Array.isArray(results)) return null;
      for (const item of results) {
        const vpir = item && item.videoPrimaryInfoRenderer;
        if (!vpir || !vpir.title) continue;
        const title = vpir.title.runs
          ? vpir.title.runs.map((r) => (r && r.text) || "").join("")
          : (vpir.title.simpleText || "");
        return String(title || "");
      }
    } catch (e) {
      // malformed initial data → fall through to the document.title fallback
    }
    return null;
  }

  /** The current video's title: ytInitialData PRIMARY (freshness-gated), else the
   *  document.title fallback with the " - YouTube" suffix stripped. "" if none. */
  function videoTitle() {
    if (ytFreshForUrl(location.href)) {
      const t = ytInitialDataVideoTitle();
      if (t && t.trim()) return t.trim();
    }
    const dt = (typeof document !== "undefined" && document.title) || "";
    return dt.replace(/\s*-\s*YouTube\s*$/i, "").trim();
  }

  // --- name cleaning + DOM tiers (unchanged — still verified) -----------------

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

  /** Cleaned owner name read used by the stale-owner guard (tier-1 style). */
  function currentOwnerClean() {
    return firstAnchorName([
      "#channel-name a",
      "ytd-channel-name yt-formatted-string",
      'ytd-channel-name a[href*="/@"]',
    ]);
  }

  /** DOM tiers (1–5) — used when ytInitialData is absent/stale or yields nothing.
   *  OWNER-SCOPED ONLY: every selector is restricted to the video's owner area
   *  (ytd-video-owner-renderer / #owner / ytd-watch-metadata / ytd-channel-name /
   *  #channel-name / #owner-channel-name). Document-wide scans are FORBIDDEN —
   *  on real /watch pages bare a[href*="/@"] / a[href*="/channel/"] also match
   *  sidebar, related-card and live-chat anchors, and the wrong-channel bug
   *  ("Remcosoys Perspective" stamped onto an xQc video, 2026-12-17) came from
   *  exactly those. If the owner area yields nothing the page stays URL-only. */
  function extractDomChannel() {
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
    // 2) owner-card @ anchors (iterated — skip the empty avatar; subscriber
    //    count stripped in clean()). All containers are owner-area elements.
    t = firstAnchorName([
      'ytd-video-owner-renderer a[href*="/@"]',
      '#owner a[href*="/@"]',
      'ytd-watch-metadata a[href*="/@"]',
    ]);
    if (t) return t;
    // 3) legacy /channel/ link NAME text WITHIN the owner containers (iterated —
    //    "Videos"/"About" rejected). Never document-wide (sidebar/related leak).
    for (const sel of [
      'ytd-video-owner-renderer a[href*="/channel/"]',
      '#owner a[href*="/channel/"]',
    ]) {
      for (const a of qAll(sel)) {
        const ct = clean(text(a));
        if (ct) return ct;
      }
    }
    // 4) dedicated owner name elements — whole text, last resort.
    for (const sel of ["#owner-channel-name", "#channel-name", "ytd-channel-name"]) {
      const nt = clean(text(q(sel)));
      if (nt) return nt;
    }
    // 5) last resort: the @handle from an OWNER-scoped anchor's href — still
    //    name-like. (The old document-wide a[href*="/@"] entry is removed: it is
    //    the sidebar/related/chat leak.)
    const hrefSels = [
      'ytd-channel-name a[href*="/@"]',
      "#channel-name a",
      'ytd-video-owner-renderer a[href*="/@"]',
      '#owner a[href*="/@"]',
      'ytd-watch-metadata a[href*="/@"]',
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

  // --- reporting + stale-owner guard -----------------------------------------

  const HREF_POLL_MS = 2000; // location.href safety-net poll cadence
  // /watch pages re-check at these extra delays (~1 s / 3 s / 8 s) so a lost
  // first message still attaches later (per-URL dedupe prevents spam).
  const WATCH_RECHECK_MS = [1000, 3000, 8000];

  let reportedUrl = null;      // last URL whose send RESOLVED — report once per page URL
  let sendPending = false;     // a send is in flight — don't duplicate while it's pending
  let lastChannel = "";        // last channel successfully reported (stale-owner marker)
  let lastReportedTitle = "";  // document.title at the last successful report
  let navSnapshotTitle = null; // document.title snapshotted at a URL change (pre-render marker)

  /** Is the DOM trustworthy for the CURRENT url? After a URL change the DOM may
   *  still show the OLD video (~0.6–0.9 s, verified) — only trust it once it has
   *  re-rendered: title moved vs the snapshot / vs the last reported title, or the
   *  owner name moved vs the last reported channel. Initial load (no snapshot): ungated. */
  function domReadyForCurrentUrl() {
    if (!navSnapshotTitle) return true; // initial load — nothing to gate against
    if (document.title !== navSnapshotTitle) return true;          // re-rendered (wrapper path)
    if (lastReportedTitle && document.title !== lastReportedTitle) return true; // poll path: title moved on
    const oc = currentOwnerClean();
    if (lastChannel && oc && oc !== lastChannel) return true;      // owner changed vs last reported channel
    return false; // DOM still shows the OLD video — do NOT stamp it onto the new URL
  }

  // --- diagnostics + message-independent handoff -------------------------------

  function isWatchHref(href) {
    return /^https?:\/\/(www\.)?youtube\.com\/watch/i.test(href);
  }

  let lastDebugWriteAt = 0; // rate-limit the EMPTY-result debug write (the observer
                           // fires on every mutation — don't spam storage.local)
  let lastHandoffAt = 0;    // rate-limit the handoff write the same way

  /** Log + store the last extraction result: storage.local `yt_debug`
   *  ({url, channel, error, ts}) — popup.js renders it so the user can see on
   *  their own machine what the extraction produced (Librewolf diagnosis).
   *  force=true always records (success / failure); empty results are rate-limited
   *  to ~1/s because the MutationObserver fires report() on every mutation. */
  function writeDebug(channel, error, force) {
    const now = Date.now();
    if (!force && !channel && now - lastDebugWriteAt < 1000) return; // empty-result spam guard
    lastDebugWriteAt = now;
    const rec = { url: location.href, channel: channel || "", error: error || null, ts: now };
    console.debug("time-tracker: yt-channel extraction", rec);
    try {
      if (api.storage && api.storage.local) api.storage.local.set({ yt_debug: rec });
    } catch (e) {
      // debug write is best-effort — never breaks tracking
    }
  }

  /** MESSAGE-INDEPENDENT handoff: store the extracted channel in storage.local
   *  `yt_channel` ({url, channel, detail_kind, ts}) — the background reads it on
   *  openPage / its ~10 s pass / the alarm and attaches detail when the url matches
   *  the open page, EVEN IF runtime.sendMessage failed (Firefox/Librewolf). Written
   *  BEFORE the send so a failed/rejected send cannot lose it. Rate-limited to ~1/s
   *  (a failing send retries on every observer tick). */
  function writeHandoff(channel) {
    const now = Date.now();
    if (lastHandoffAt && now - lastHandoffAt < 1000) return;
    lastHandoffAt = now;
    try {
      if (api.storage && api.storage.local) {
        api.storage.local.set({
          yt_channel: { url: location.href, channel, detail_kind: "channel", ts: now },
        });
      }
    } catch (e) {
      // handoff write is best-effort — the message path still carries the channel
    }
  }

  function report() {
    try {
      if (!/^https?:\/\/(www\.)?youtube\.com\//i.test(location.href)) return;
      if (reportedUrl === location.href) return; // already reported for this exact page
      if (sendPending) return; // a send is in flight — its .then stamps reportedUrl

      let channel = "";
      // 0) ytInitialData PRIMARY — freshness-gated (stale on SPA navigation).
      if (ytFreshForUrl(location.href)) {
        const o = ytInitialDataOwner();
        if (o) channel = clean(o.title);
      }
      // DOM tiers (1–5) — gated on re-render after a URL change (stale-owner guard).
      if (!channel && domReadyForCurrentUrl()) {
        channel = extractDomChannel();
      }
      // 6) ytInitialData canonical handle — final last resort (freshness-gated).
      if (!channel && ytFreshForUrl(location.href)) {
        const o = ytInitialDataOwner();
        if (o) {
          const m = /\/@([^/?#]+)/.exec(o.canonical || "");
          if (m) channel = clean(m[1]);
        }
      }
      if (!channel) {
        // Nothing usable yet — record the empty result (what the page produced)
        // for diagnosis; a later re-check retries.
        writeDebug("", null, false);
        return;
      }

      // MESSAGE-INDEPENDENT handoff FIRST — survives a failed sendMessage.
      writeHandoff(channel);

      sendPending = true;
      const href = location.href;
      // `url` rides along so the background can reject late messages read from an
      // older video (openSeq/URL guard).
      Promise.resolve(api.runtime.sendMessage({ type: "yt-channel", channel, url: href }))
        .then(() => {
          sendPending = false;
          // Stamp reportedUrl ONLY AFTER the send resolves — a send that never got
          // through must stay retryable by a later re-check.
          reportedUrl = href;
          lastChannel = channel;
          lastReportedTitle = document.title;
          writeDebug(channel, null, true);
        })
        .catch((e) => {
          // background momentarily unavailable / rejected — reportedUrl stays unset
          // so a later re-check retries this page. Record the failure for diagnosis.
          sendPending = false;
          writeDebug(channel, (e && e.message) || String(e), true);
        });
    } catch (e) {
      // sendMessage can throw synchronously when the background is unavailable —
      // leave reportedUrl unset so a later re-check retries.
      sendPending = false;
      writeDebug("", (e && e.message) || String(e), true);
    }
  }

  // --- Tier 2: media playback transitions (the <video> element watcher) ---------
  // YouTube's /watch page hosts a single <video> element. Watching its play / pause /
  // ended / loadedmetadata events lets the background open / update / close the
  // tab's MEDIA session with the rich video title and exact playback boundaries —
  // the audible-discovery Tier 1 can lag the actual playback start by up to a sync
  // pass, and it cannot tell a pause from a continue. Messages ride the SAME
  // runtime channel as the channel report: {type:"yt-media", event, title, url}.
  // The background derives the video identity from the url's v= param, so no extra
  // field is needed. These are discrete user/player transitions — no dedupe or
  // rate-limit needed (a repeated play/loadedmetadata is a cheap no-op in the
  // background: a same-video play only adopts a title the session lacks, and
  // loadedmetadata never opens a session by itself).

  let watchedVideo = null; // the <video> element we've attached listeners to

  /** Send one playback-transition message. Best-effort: a failed send is simply
   *  re-derived by the Tier 1 audible discovery + the next transition. */
  function sendYtMedia(event) {
    try {
      if (!/^https?:\/\/(www\.)?youtube\.com\//i.test(location.href)) return;
      const msg = { type: "yt-media", event, title: videoTitle(), url: location.href };
      Promise.resolve(api.runtime.sendMessage(msg)).catch(() => {});
    } catch (e) {
      // sendMessage can throw when the background is unavailable — never break the page.
    }
  }

  /** Find the page's <video> element and (once per element) attach the playback
   *  listeners. Idempotent + cheap: the href poll and the MutationObserver call this
   *  repeatedly so the watcher attaches as soon as the player creates/replaces the
   *  element (SPA navigation may reuse or swap it). A video already PLAYING when we
   *  attach (document_idle mid-playback) gets a "play" message so the session opens
   *  immediately instead of waiting for the next transition. */
  function watchVideoElement() {
    let v = null;
    try {
      v = document.querySelector("video");
    } catch (e) {
      return;
    }
    if (!v || v === watchedVideo) return;
    watchedVideo = v;
    v.addEventListener("play", () => sendYtMedia("play"));
    v.addEventListener("pause", () => sendYtMedia("pause"));
    v.addEventListener("ended", () => sendYtMedia("ended"));
    v.addEventListener("loadedmetadata", () => sendYtMedia("loadedmetadata"));
    // Catch an already-playing video (metadata ready, not paused/ended).
    try {
      if (!v.paused && !v.ended && v.readyState >= 1) sendYtMedia("play");
    } catch (e) {
      // readyState access is safe on a real <video>; guard anyway.
    }
  }

  // --- navigation detection ---------------------------------------------------
  // YouTube switches videos via History-API pushState/replaceState — NO popstate or
  // hashchange fires. Wrapping those methods detects navigation immediately; the
  // href poll is the safety net for navigations that bypass the wrapper.

  let lastSeenHref = location.href;
  let lastYtRef = (typeof window !== "undefined" && window.ytInitialData) || null;

  function checkHref() {
    if (location.href !== lastSeenHref) {
      lastSeenHref = location.href;
      onNavigate();
    }
    // Safety net: if YouTube ever REPLACES ytInitialData (some navigations do),
    // re-evaluate the sources. reportedUrl still dedupes per exact URL.
    const yt = (typeof window !== "undefined" && window.ytInitialData) || null;
    if (yt !== lastYtRef) {
      lastYtRef = yt;
      scheduleRechecks();
    }
    // Tier 2 safety net: the player may create/replace the <video> element after
    // load or on SPA navigation — (re)attach the playback watcher (idempotent).
    watchVideoElement();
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
    // A new URL: allow a fresh report for the next page. Snapshot the CURRENT
    // document.title (pre-render — pushState is synchronous with the click) so the
    // DOM tiers stay gated until the page re-renders for the new URL.
    reportedUrl = null;
    navSnapshotTitle = document.title;
    scheduleRechecks();
  }

  function scheduleRechecks() {
    // YouTube fills the owner area asynchronously; retry a few times so a slow
    // render still lands (each report() is guarded by reportedUrl + the gate).
    // 2000 ms stays inside the background's 2.5 s detail hold (merge-safe).
    // /watch pages ALSO re-check at ~1 s / 3 s / 8 s so a lost first message
    // still attaches later (the background accepts late attaches merge-safe).
    setTimeout(report, 300);
    setTimeout(report, 1200);
    setTimeout(report, 2000);
    if (isWatchHref(location.href)) {
      for (const ms of WATCH_RECHECK_MS) setTimeout(report, ms);
    }
  }

  window.addEventListener("popstate", onNavigate);
  window.addEventListener("hashchange", onNavigate);

  // MutationObserver: stays ALIVE for the page's whole lifetime (throttled) so late
  // DOM fills on every SPA page still land — it no longer disconnects after reporting.
  let observer = null;
  let observerPending = false;
  function scheduleReportFromDom() {
    if (observerPending) return;
    observerPending = true;
    setTimeout(() => {
      observerPending = false;
      report();
      watchVideoElement(); // Tier 2: attach the playback watcher as soon as the player renders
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
  watchVideoElement(); // Tier 2: attach the playback watcher (catches an already-playing video)
  setInterval(checkHref, HREF_POLL_MS); // safety-net href poll
})();