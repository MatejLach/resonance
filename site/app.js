/* ==========================================================================
   Resonance Website Interactivity
   - OS / architecture auto-detection & download platform switcher
   - Screenshot showcase tabs & zoom lightbox
   - Docs & Developer Portal sidebar switching, URL hash sync, and live search
   - OpenAPI endpoint tag filtering & instant search
   - One-click clipboard copy for code blocks and SHA-256 checksums
   ========================================================================== */

(function () {
  "use strict";

  // Mobile navigation drawer
  const menuBtn = document.getElementById("mobile-menu-btn");
  const siteNav = document.getElementById("site-nav");
  if (menuBtn && siteNav) {
    const closeNav = () => {
      siteNav.classList.remove("open");
      menuBtn.setAttribute("aria-expanded", "false");
    };
    menuBtn.addEventListener("click", (ev) => {
      ev.stopPropagation();
      const open = siteNav.classList.toggle("open");
      menuBtn.setAttribute("aria-expanded", String(open));
    });
    siteNav.querySelectorAll("a").forEach((link) => {
      link.addEventListener("click", closeNav);
    });
    document.addEventListener("click", (ev) => {
      if (siteNav.classList.contains("open") && !ev.target.closest(".site-header")) {
        closeNav();
      }
    });
    document.addEventListener("keydown", (ev) => {
      if (ev.key === "Escape" && siteNav.classList.contains("open")) {
        closeNav();
      }
    });
  }

  // Detect visitor OS / architecture for default download tab
  function detectPlatformKey() {
    const ua = (navigator.userAgent || "").toLowerCase();
    const plat = (navigator.platform || "").toLowerCase();
    const archHint =
      (navigator.userAgentData && navigator.userAgentData.architecture
        ? navigator.userAgentData.architecture
        : ""
      ).toLowerCase();

    if (ua.includes("win") || plat.includes("win")) {
      return "windows-x64";
    }
    if (ua.includes("mac") || plat.includes("mac")) {
      return "macos";
    }
    if (
      archHint.includes("arm") ||
      ua.includes("aarch64") ||
      ua.includes("arm64") ||
      plat.includes("aarch64") ||
      plat.includes("arm")
    ) {
      return "linux-aarch64";
    }
    return "linux-x64";
  }

  // Platform switcher on Homepage Download Center
  const platformCards = Array.from(document.querySelectorAll("[data-platform-tab]"));
  const platformPanels = Array.from(document.querySelectorAll("[data-platform-panel]"));

  function activatePlatform(key) {
    if (!platformCards.length) return;
    let found = false;
    platformCards.forEach((card) => {
      const match = card.getAttribute("data-platform-tab") === key;
      if (match) found = true;
      card.classList.toggle("active", match);
      card.setAttribute("aria-selected", String(match));
    });
    if (!found && platformCards[0]) {
      key = platformCards[0].getAttribute("data-platform-tab");
      platformCards[0].classList.add("active");
      platformCards[0].setAttribute("aria-selected", "true");
    }
    platformPanels.forEach((panel) => {
      const match = panel.getAttribute("data-platform-panel") === key;
      panel.hidden = !match;
    });
  }

  if (platformCards.length) {
    platformCards.forEach((card) => {
      card.addEventListener("click", (ev) => {
        // Allow direct click on the primary download link inside the card to proceed cleanly
        if (ev.target.closest("a.btn")) return;
        activatePlatform(card.getAttribute("data-platform-tab"));
      });
      card.addEventListener("keydown", (ev) => {
        if (ev.key === "Enter" || ev.key === " ") {
          ev.preventDefault();
          activatePlatform(card.getAttribute("data-platform-tab"));
        }
      });
    });

    const detected = detectPlatformKey();
    activatePlatform(detected);

    const detectedHint = document.getElementById("detected-platform-hint");
    const labels = {
      "linux-x64": "Linux (x86_64)",
      "linux-aarch64": "Linux (aarch64)",
      macos: "macOS (Apple Silicon)",
      "windows-x64": "Windows (x86_64)",
    };
    if (detectedHint && labels[detected]) {
      detectedHint.textContent = `Detected ${labels[detected]}`;
    }
  }

  // Screenshot showcase tabs, automatic cycling, and lightbox
  const showcaseSection = document.getElementById("showcase-section") || document.querySelector(".showcase-section");
  const showcaseTabs = Array.from(document.querySelectorAll("[data-showcase-tab]"));
  const showcaseSlides = Array.from(document.querySelectorAll("[data-showcase-slide]"));
  const showcaseTitle = document.getElementById("showcase-window-title");
  const showcaseAutoplayBtn = document.getElementById("showcase-autoplay-toggle");
  const SHOWCASE_INTERVAL_MS = 5500;

  let activeShowcaseIdx = Math.max(
    0,
    showcaseTabs.findIndex((tab) => tab.classList.contains("active"))
  );
  let showcaseTimer = null;
  let showcaseStartedAt = 0;
  let showcaseRemainingMs = SHOWCASE_INTERVAL_MS;
  const prefersReducedMotion =
    typeof window.matchMedia === "function" &&
    window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  let showcaseUserPaused = prefersReducedMotion;
  let showcaseHoverPaused = false;
  let showcaseFocusPaused = false;
  let showcaseLightboxOpen = false;
  let showcaseDocHidden = document.hidden;
  let showcaseOffscreen = false;

  const PAUSE_ICON_SVG =
    '<svg class="showcase-autoplay-icon" viewBox="0 0 16 16" width="12" height="12" fill="currentColor" aria-hidden="true"><rect x="3" y="2.5" width="3.5" height="11" rx="1"/><rect x="9.5" y="2.5" width="3.5" height="11" rx="1"/></svg><span class="showcase-autoplay-label">Pause</span>';
  const PLAY_ICON_SVG =
    '<svg class="showcase-autoplay-icon" viewBox="0 0 16 16" width="12" height="12" fill="currentColor" aria-hidden="true"><path d="M4 2.5l9.5 5.5L4 13.5z"/></svg><span class="showcase-autoplay-label">Auto</span>';

  const preloadedShowcaseSrcs = new Set();

  function preloadShowcaseSlide(idx) {
    const slide = showcaseSlides[idx];
    if (!slide) return;
    const img = slide.querySelector(".showcase-real-img");
    if (!img) return;
    if (img.getAttribute("loading") === "lazy") {
      img.setAttribute("loading", "eager");
    }
    const src = img.getAttribute("src");
    if (src && !preloadedShowcaseSrcs.has(src)) {
      preloadedShowcaseSrcs.add(src);
      const pre = new Image();
      pre.src = src;
    }
  }

  function isShowcasePaused() {
    return (
      showcaseUserPaused ||
      showcaseHoverPaused ||
      showcaseFocusPaused ||
      showcaseLightboxOpen ||
      showcaseDocHidden ||
      showcaseOffscreen
    );
  }

  function syncShowcaseUiState() {
    if (showcaseSection) {
      showcaseSection.style.setProperty("--showcase-interval", `${SHOWCASE_INTERVAL_MS}ms`);
      showcaseSection.classList.toggle(
        "is-autoplaying",
        showcaseTabs.length > 1 && !showcaseUserPaused
      );
      showcaseSection.classList.toggle("is-paused", isShowcasePaused());
    }
    if (showcaseAutoplayBtn) {
      showcaseAutoplayBtn.setAttribute("aria-pressed", String(showcaseUserPaused));
      showcaseAutoplayBtn.setAttribute(
        "aria-label",
        showcaseUserPaused
          ? "Resume automatic screenshot cycling"
          : "Pause automatic screenshot cycling"
      );
      showcaseAutoplayBtn.setAttribute(
        "title",
        showcaseUserPaused ? "Resume automatic cycling" : "Pause automatic cycling"
      );
      showcaseAutoplayBtn.innerHTML = showcaseUserPaused ? PLAY_ICON_SVG : PAUSE_ICON_SVG;
    }
  }

  function pauseShowcaseTimer() {
    if (showcaseTimer !== null) {
      clearTimeout(showcaseTimer);
      showcaseTimer = null;
      const elapsed = Date.now() - showcaseStartedAt;
      showcaseRemainingMs = Math.max(250, showcaseRemainingMs - elapsed);
    }
    syncShowcaseUiState();
  }

  function scheduleShowcaseTimer() {
    if (showcaseTabs.length <= 1) return;
    syncShowcaseUiState();
    if (isShowcasePaused()) {
      if (showcaseTimer !== null) {
        clearTimeout(showcaseTimer);
        showcaseTimer = null;
      }
      return;
    }
    if (showcaseTimer !== null) return;
    showcaseStartedAt = Date.now();
    showcaseTimer = window.setTimeout(() => {
      showcaseTimer = null;
      const nextIdx = (activeShowcaseIdx + 1) % showcaseTabs.length;
      const nextId = showcaseTabs[nextIdx]?.getAttribute("data-showcase-tab");
      if (nextId) activateShowcase(nextId, { resetCycle: true });
    }, showcaseRemainingMs);
  }

  function updateShowcasePlayback() {
    if (isShowcasePaused()) {
      pauseShowcaseTimer();
    } else {
      scheduleShowcaseTimer();
    }
  }

  function activateShowcase(id, { resetCycle = true } = {}) {
    const nextIdx = showcaseTabs.findIndex((tab) => tab.getAttribute("data-showcase-tab") === id);
    if (nextIdx !== -1) {
      activeShowcaseIdx = nextIdx;
    }
    showcaseTabs.forEach((tab) => {
      const match = tab.getAttribute("data-showcase-tab") === id;
      if (match && resetCycle && tab.classList.contains("active")) {
        // Restart the active tab progress bar cleanly when re-selecting or resetting cycle.
        tab.classList.remove("active");
        void tab.offsetWidth;
      }
      tab.classList.toggle("active", match);
      tab.setAttribute("aria-selected", String(match));
    });
    showcaseSlides.forEach((slide) => {
      const match = slide.getAttribute("data-showcase-slide") === id;
      slide.classList.toggle("active", match);
      if (match && showcaseTitle) {
        showcaseTitle.textContent = slide.getAttribute("data-window-title") || "Resonance";
      }
    });
    if (showcaseSlides.length > 1) {
      preloadShowcaseSlide((activeShowcaseIdx + 1) % showcaseSlides.length);
    }
    if (resetCycle) {
      if (showcaseTimer !== null) {
        clearTimeout(showcaseTimer);
        showcaseTimer = null;
      }
      showcaseRemainingMs = SHOWCASE_INTERVAL_MS;
      scheduleShowcaseTimer();
    }
  }

  if (showcaseTabs.length > 0) {
    showcaseTabs.forEach((tab, idx) => {
      tab.addEventListener("click", () => {
        activateShowcase(tab.getAttribute("data-showcase-tab"), { resetCycle: true });
      });
      tab.addEventListener("keydown", (ev) => {
        let targetIdx = null;
        if (ev.key === "ArrowRight") targetIdx = (idx + 1) % showcaseTabs.length;
        else if (ev.key === "ArrowLeft") targetIdx = (idx - 1 + showcaseTabs.length) % showcaseTabs.length;
        else if (ev.key === "Home") targetIdx = 0;
        else if (ev.key === "End") targetIdx = showcaseTabs.length - 1;
        if (targetIdx !== null) {
          ev.preventDefault();
          const targetTab = showcaseTabs[targetIdx];
          targetTab.focus();
          activateShowcase(targetTab.getAttribute("data-showcase-tab"), { resetCycle: true });
        }
      });
    });

    if (showcaseAutoplayBtn) {
      showcaseAutoplayBtn.addEventListener("click", () => {
        showcaseUserPaused = !showcaseUserPaused;
        if (!showcaseUserPaused) {
          // Restart the current slide's countdown cleanly when resuming manually.
          showcaseRemainingMs = SHOWCASE_INTERVAL_MS;
          const activeId = showcaseTabs[activeShowcaseIdx]?.getAttribute("data-showcase-tab");
          if (activeId) activateShowcase(activeId, { resetCycle: true });
        } else {
          updateShowcasePlayback();
        }
      });
    }

    const showcaseHoverTarget = showcaseSection?.querySelector(".container") || showcaseSection;
    if (showcaseHoverTarget) {
      showcaseHoverTarget.addEventListener("mouseenter", () => {
        showcaseHoverPaused = true;
        updateShowcasePlayback();
      });
      showcaseHoverTarget.addEventListener("mouseleave", () => {
        showcaseHoverPaused = false;
        updateShowcasePlayback();
      });
      showcaseHoverTarget.addEventListener("focusin", (ev) => {
        if (ev.target && typeof ev.target.matches === "function" && ev.target.matches(":focus-visible")) {
          showcaseFocusPaused = true;
          updateShowcasePlayback();
        }
      });
      showcaseHoverTarget.addEventListener("focusout", (ev) => {
        if (!showcaseHoverTarget.contains(ev.relatedTarget)) {
          showcaseFocusPaused = false;
          updateShowcasePlayback();
        }
      });
    }

    document.addEventListener("visibilitychange", () => {
      showcaseDocHidden = document.hidden;
      updateShowcasePlayback();
    });

    if (showcaseSection && typeof IntersectionObserver === "function") {
      const observer = new IntersectionObserver(
        (entries) => {
          const entry = entries[0];
          if (!entry) return;
          showcaseOffscreen = !entry.isIntersecting;
          updateShowcasePlayback();
        },
        { threshold: 0.15 }
      );
      observer.observe(showcaseSection);
    }

    if (showcaseSlides.length > 1) {
      preloadShowcaseSlide((activeShowcaseIdx + 1) % showcaseSlides.length);
    }
    syncShowcaseUiState();
    scheduleShowcaseTimer();
  }

  const lightbox = document.getElementById("screenshot-lightbox");
  const lightboxImg = document.getElementById("lightbox-img");
  const lightboxClose = document.getElementById("lightbox-close");

  if (lightbox && lightboxImg) {
    document.querySelectorAll(".showcase-real-img").forEach((img) => {
      img.addEventListener("click", () => {
        lightboxImg.src = img.getAttribute("src");
        lightboxImg.alt = img.getAttribute("alt") || "Resonance screenshot";
        lightbox.classList.add("open");
        showcaseLightboxOpen = true;
        updateShowcasePlayback();
      });
    });
    const closeLightbox = () => {
      if (!lightbox.classList.contains("open")) return;
      lightbox.classList.remove("open");
      showcaseLightboxOpen = false;
      updateShowcasePlayback();
    };
    if (lightboxClose) lightboxClose.addEventListener("click", closeLightbox);
    lightbox.addEventListener("click", (ev) => {
      if (ev.target === lightbox) closeLightbox();
    });
    document.addEventListener("keydown", (ev) => {
      if (ev.key === "Escape") closeLightbox();
    });
  }

  // Toast notification helper
  const copyToast = document.getElementById("copy-toast");
  let toastTimer = null;
  function showToast(msg) {
    if (!copyToast) return;
    copyToast.textContent = msg;
    copyToast.classList.add("visible");
    if (toastTimer) clearTimeout(toastTimer);
    toastTimer = setTimeout(() => {
      copyToast.classList.remove("visible");
    }, 1800);
  }

  // Docs & Developer Documentation sidebar switching + deep-link section anchors
  const sidebarButtons = Array.from(document.querySelectorAll("[data-doc-tab]"));
  const sidebarItems = Array.from(document.querySelectorAll("[data-sidebar-item]"));
  const subTocs = Array.from(document.querySelectorAll("[data-subtoc-for]"));
  const docPanels = Array.from(document.querySelectorAll("[data-doc-panel]"));

  const TAB_ALIASES = {
    "plugins-abi": "plugins",
    "official-plugins": "plugins",
    "core-openapi": "core-api",
    "bridge-openapi": "bridge-api",
    "rest-reference": "rest-api",
  };

  function resolveHashTarget(rawHash) {
    const raw = String(rawHash || "").replace(/^#/, "");
    let cleaned = raw;
    try {
      cleaned = decodeURIComponent(raw);
    } catch {
      cleaned = raw;
    }
    cleaned = cleaned.trim();
    if (!cleaned) {
      return { tab: docPanels[0]?.getAttribute("data-doc-panel") || "", section: "" };
    }

    const slashIdx = cleaned.indexOf("/");
    if (slashIdx !== -1) {
      const rawTab = cleaned.slice(0, slashIdx);
      const tab = TAB_ALIASES[rawTab] || rawTab;
      const section = cleaned.slice(slashIdx + 1).replace(/^\/+/, "");
      return { tab, section };
    }

    const mapped = TAB_ALIASES[cleaned] || cleaned;
    if (docPanels.some((p) => p.getAttribute("data-doc-panel") === mapped)) {
      return { tab: mapped, section: "" };
    }

    // Fallback: match bare section slug inside any panel (e.g. #writing-plugins-in-other-languages)
    const matchingHeading = document.querySelector(`[data-section-slug="${CSS.escape(cleaned)}"]`);
    if (matchingHeading) {
      const panel = matchingHeading.closest("[data-doc-panel]");
      if (panel) {
        return { tab: panel.getAttribute("data-doc-panel"), section: cleaned };
      }
    }

    return { tab: docPanels[0]?.getAttribute("data-doc-panel") || "", section: "" };
  }

  function findSectionElement(tabId, sectionSlug) {
    if (!sectionSlug) return null;
    const exact = document.getElementById(`${tabId}--${sectionSlug}`);
    if (exact) return exact;
    // Fallback if caller linked with a leading number prefix (e.g. 6-1-writing-plugins...)
    const stripped = sectionSlug.replace(/^\d+(?:-\d+)*-/, "");
    if (stripped && stripped !== sectionSlug) {
      const alt = document.getElementById(`${tabId}--${stripped}`);
      if (alt) return alt;
    }
    const panel = docPanels.find((p) => p.getAttribute("data-doc-panel") === tabId);
    if (!panel) return null;
    return (
      panel.querySelector(`[data-section-slug="${CSS.escape(sectionSlug)}"]`) ||
      panel.querySelector(`[data-section-slug*="${CSS.escape(stripped || sectionSlug)}"]`)
    );
  }

  function highlightSubToc(tabId, sectionSlug) {
    subTocs.forEach((toc) => {
      const isActiveTab = toc.getAttribute("data-subtoc-for") === tabId;
      toc.hidden = !isActiveTab;
      toc.querySelectorAll(".subtoc-link").forEach((link) => {
        const jump = link.getAttribute("data-doc-jump") || "";
        const match = isActiveTab && sectionSlug && jump === `${tabId}/${sectionSlug}`;
        link.classList.toggle("active", Boolean(match));
      });
    });
  }

  const portalSidebar = document.getElementById("portal-sidebar");
  const portalSidebarToggle = document.getElementById("portal-sidebar-toggle");
  const portalSidebarActiveLabel = document.getElementById("portal-sidebar-active-label");

  function setPortalSidebarOpen(open) {
    if (!portalSidebar || !portalSidebarToggle) return;
    portalSidebar.classList.toggle("open", open);
    portalSidebarToggle.setAttribute("aria-expanded", String(open));
  }

  if (portalSidebar && portalSidebarToggle) {
    portalSidebarToggle.addEventListener("click", () => {
      setPortalSidebarOpen(!portalSidebar.classList.contains("open"));
    });
    document.addEventListener("keydown", (ev) => {
      if (ev.key === "Escape" && portalSidebar.classList.contains("open")) {
        setPortalSidebarOpen(false);
      }
    });
  }

  function revealInOpenApiExplorer(el) {
    const explorer = el.closest("[data-openapi-explorer]");
    if (!explorer) return;
    const item = el.closest("[data-endpoint-item]");
    const group = el.closest("[data-endpoint-group]");
    const isHidden =
      (item && item.style.display === "none") ||
      (group && group.style.display === "none");
    if (isHidden && typeof explorer.__resetOpenApiFilter === "function") {
      explorer.__resetOpenApiFilter();
    }
  }

  function pulseSchemaHighlight(el) {
    el.classList.remove("schema-highlight");
    void el.offsetWidth;
    el.classList.add("schema-highlight");
    window.setTimeout(() => {
      el.classList.remove("schema-highlight");
    }, 1800);
  }

  function activateDocTarget(rawTarget, { pushHash = false, pushHistory = false, smooth = true } = {}) {
    if (!docPanels.length) return;
    let { tab, section } = resolveHashTarget(rawTarget);
    if (!docPanels.some((p) => p.getAttribute("data-doc-panel") === tab)) {
      tab = docPanels[0].getAttribute("data-doc-panel");
      section = "";
    }

    let activeLabel = "";
    sidebarButtons.forEach((btn) => {
      const active = btn.getAttribute("data-doc-tab") === tab;
      btn.classList.toggle("active", active);
      btn.setAttribute("aria-current", active ? "page" : "false");
      if (active) activeLabel = (btn.textContent || "").trim();
    });
    if (portalSidebarActiveLabel && activeLabel) {
      portalSidebarActiveLabel.textContent = activeLabel;
    }

    docPanels.forEach((panel) => {
      const active = panel.getAttribute("data-doc-panel") === tab;
      panel.classList.toggle("active", active);
      if (active) {
        renderMermaidInPanel(panel);
      }
    });

    const targetEl = findSectionElement(tab, section);
    const resolvedSlug = targetEl ? targetEl.getAttribute("data-section-slug") || section : "";
    const subTocSlug = resolvedSlug.startsWith("schema-") ? "schemas" : resolvedSlug;
    highlightSubToc(tab, subTocSlug);

    if (pushHash) {
      setPortalSidebarOpen(false);
      if (tab) {
        const nextHash = resolvedSlug ? `#${tab}/${resolvedSlug}` : `#${tab}`;
        if (pushHistory && window.location.hash !== nextHash) {
          history.pushState(null, "", nextHash);
        } else {
          history.replaceState(null, "", nextHash);
        }
      }
    }

    if (targetEl) {
      revealInOpenApiExplorer(targetEl);
      if (targetEl.tagName === "DETAILS") {
        targetEl.open = true;
      }
      requestAnimationFrame(() => {
        targetEl.scrollIntoView({ behavior: smooth ? "smooth" : "auto", block: "start" });
        if (targetEl.hasAttribute("data-schema-card")) {
          pulseSchemaHighlight(targetEl);
        }
      });
    } else if (pushHash) {
      window.scrollTo({ top: 0, behavior: smooth ? "smooth" : "auto" });
    }
  }

  let mermaidPromise = null;
  function renderMermaidInPanel(panel) {
    const nodes = Array.from(panel.querySelectorAll(".mermaid:not([data-processed])"));
    if (!nodes.length) return;
    if (!mermaidPromise) {
      mermaidPromise = import("https://cdn.jsdelivr.net/npm/mermaid@11/dist/mermaid.esm.min.mjs")
        .then((mod) => {
          const mermaid = mod.default;
          mermaid.initialize({
            startOnLoad: false,
            theme: "dark",
            themeVariables: {
              darkMode: true,
              background: "#0b0d13",
              primaryColor: "#1a1e2b",
              primaryTextColor: "#f8fafc",
              primaryBorderColor: "#3b82f6",
              lineColor: "#64748b",
              secondaryColor: "#141721",
              tertiaryColor: "#11131a",
            },
          });
          return mermaid;
        })
        .catch(() => null);
    }
    mermaidPromise.then((mermaid) => {
      if (!mermaid) return;
      mermaid.run({ nodes }).catch(() => {});
    });
  }

  if (sidebarButtons.length && docPanels.length) {
    sidebarButtons.forEach((btn) => {
      btn.addEventListener("click", () => {
        activateDocTarget(btn.getAttribute("data-doc-tab"), { pushHash: true, smooth: true });
      });
    });

    // Support internal doc cross-links, clickable OpenAPI schema jumps, and section copy anchors
    document.addEventListener("click", (ev) => {
      const schemaJump = ev.target.closest("[data-schema-jump]");
      if (schemaJump) {
        ev.preventDefault();
        activateDocTarget(schemaJump.getAttribute("data-schema-jump"), {
          pushHash: true,
          pushHistory: true,
          smooth: true,
        });
        return;
      }

      const jumpEl = ev.target.closest("[data-doc-jump]");
      if (jumpEl) {
        ev.preventDefault();
        activateDocTarget(jumpEl.getAttribute("data-doc-jump"), { pushHash: true, smooth: true });
        return;
      }

      const anchorEl = ev.target.closest("[data-anchor-copy]");
      if (anchorEl) {
        ev.preventDefault();
        ev.stopPropagation();
        const hashVal = anchorEl.getAttribute("data-anchor-copy") || "";
        activateDocTarget(hashVal, { pushHash: true, smooth: true });
        const fullUrl = new URL(hashVal, window.location.href).href;
        navigator.clipboard?.writeText(fullUrl).then(
          () => showToast("Section link copied"),
          () => showToast("Link updated in address bar")
        );
      }
    });

    const initialHash = (window.location.hash || "").replace(/^#/, "");
    activateDocTarget(initialHash || docPanels[0].getAttribute("data-doc-panel"), {
      pushHash: false,
      smooth: false,
    });

    window.addEventListener("hashchange", () => {
      const target = (window.location.hash || "").replace(/^#/, "");
      if (target) activateDocTarget(target, { pushHash: false, smooth: true });
    });
  }

  // Sidebar filter search in User / Developer Documentation
  const sidebarSearch = document.getElementById("portal-sidebar-search");
  if (sidebarSearch && sidebarItems.length) {
    sidebarSearch.addEventListener("input", () => {
      const q = sidebarSearch.value.trim().toLowerCase();
      sidebarItems.forEach((item) => {
        const btn = item.querySelector("[data-doc-tab]");
        const text = (btn?.textContent || "").toLowerCase();
        const keywords = (btn?.getAttribute("data-keywords") || "").toLowerCase();
        const visible = !q || text.includes(q) || keywords.includes(q);
        item.style.display = visible ? "" : "none";
      });
    });
  }

  // OpenAPI interactive explorer search & tag filter
  document.querySelectorAll("[data-openapi-explorer]").forEach((root) => {
    const searchInput = root.querySelector("[data-openapi-search]");
    const tagPills = Array.from(root.querySelectorAll("[data-openapi-tag]"));
    const groups = Array.from(root.querySelectorAll("[data-endpoint-group]"));
    let activeTag = "all";

    function applyFilter() {
      const q = searchInput ? searchInput.value.trim().toLowerCase() : "";
      groups.forEach((group) => {
        const groupTag = group.getAttribute("data-endpoint-group");
        const tagAllowed = activeTag === "all" || activeTag === groupTag;
        let visibleCount = 0;
        group.querySelectorAll("[data-endpoint-item]").forEach((item) => {
          const hay = (item.getAttribute("data-search") || "").toLowerCase();
          const show = tagAllowed && (!q || hay.includes(q));
          item.style.display = show ? "" : "none";
          if (show) visibleCount += 1;
        });
        group.style.display = visibleCount > 0 ? "" : "none";
      });
    }

    root.__resetOpenApiFilter = () => {
      activeTag = "all";
      if (searchInput) searchInput.value = "";
      tagPills.forEach((p) =>
        p.classList.toggle("active", p.getAttribute("data-openapi-tag") === "all")
      );
      applyFilter();
    };

    if (searchInput) {
      searchInput.addEventListener("input", applyFilter);
    }
    tagPills.forEach((pill) => {
      pill.addEventListener("click", () => {
        activeTag = pill.getAttribute("data-openapi-tag") || "all";
        tagPills.forEach((p) => p.classList.toggle("active", p === pill));
        applyFilter();
      });
    });
  });

  // Clipboard copy buttons (code blocks & SHA-256 checksums)
  document.addEventListener("click", (ev) => {
    const copyBtn = ev.target.closest("[data-copy-text]");
    if (copyBtn) {
      const text = copyBtn.getAttribute("data-copy-text") || "";
      navigator.clipboard?.writeText(text).then(
        () => {
          const orig = copyBtn.textContent;
          copyBtn.textContent = "Copied";
          showToast("Copied to clipboard");
          setTimeout(() => {
            copyBtn.textContent = orig;
          }, 1400);
        },
        () => showToast("Clipboard permission unavailable")
      );
      return;
    }

    const codeBtn = ev.target.closest(".copy-code-btn");
    if (codeBtn) {
      const pre = codeBtn.parentElement?.querySelector("pre");
      const text = pre ? pre.textContent : "";
      navigator.clipboard?.writeText(text || "").then(
        () => {
          codeBtn.textContent = "Copied";
          setTimeout(() => {
            codeBtn.textContent = "Copy";
          }, 1400);
        },
        () => showToast("Clipboard permission unavailable")
      );
    }
  });
})();
