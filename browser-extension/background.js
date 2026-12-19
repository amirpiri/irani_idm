const APP_SCHEME = "iranidm://download?url=";
const NATIVE_HOST = "com.iranidm.browser";
const CONSENT_VERSION = 2;
const FRESH_DOWNLOAD_MS = 20000;
const URL_WAIT_MS = 4000;
const WORKER_STARTED_AT = Date.now();
let consentPromptRequested = false;
// Chromium may expose the WebExtensions `browser` compatibility namespace.
// Only Firefox supports the data_collection permission fields used below.
const isFirefox = typeof navigator !== "undefined" && /Firefox\//.test(navigator.userAgent);

const seenDownloadIds = new Set();
const handingOffIds = new Set();
const waitingForUrl = new Map();
const pendingCreatedDownloads = [];
let startupReady = isFirefox;

function lastErrorMessage() {
  return chrome.runtime.lastError?.message || "";
}

function callDownloads(method, ...args) {
  return new Promise((resolve) => {
    if (!chrome.downloads?.[method]) {
      resolve({ ok: false, error: `${method} is unavailable` });
      return;
    }
    chrome.downloads[method](...args, (...results) => {
      const error = lastErrorMessage();
      resolve({ ok: !error, error, results });
    });
  });
}

function searchDownloads(query) {
  return new Promise((resolve) => {
    chrome.downloads.search(query, (downloads) => {
      if (chrome.runtime.lastError) {
        resolve({ ok: false, error: chrome.runtime.lastError.message, downloads: [] });
        return;
      }
      resolve({ ok: true, downloads: downloads || [] });
    });
  });
}

function readLocalSettings() {
  return new Promise((resolve) => {
    chrome.storage.local.get({
      downloadHandoffEnabled: false,
      downloadHandoffConsentVersion: 0,
      downloadHandoffDecisionMade: null,
      downloadHandoffPrompted: false,
    }, resolve);
  });
}

function httpUrl(value) {
  const url = String(value || "").trim();
  return /^https?:\/\//i.test(url) ? url : "";
}

function downloadUrl(download) {
  return httpUrl(download?.finalUrl) || httpUrl(download?.url);
}

function downloadStartedAt(download) {
  const started = Date.parse(download?.startTime || "");
  return Number.isFinite(started) ? started : null;
}

function isHistoricalDownload(download) {
  const started = downloadStartedAt(download);
  if (started !== null && started < WORKER_STARTED_AT - 2000 && Date.now() - started > FRESH_DOWNLOAD_MS) {
    return true;
  }
  if ((download?.state === "complete" || download?.state === "interrupted") && started !== null && started < WORKER_STARTED_AT - 1000) {
    return true;
  }
  return false;
}

function rememberDownload(id) {
  if (!Number.isInteger(id)) return;
  seenDownloadIds.add(id);
  if (chrome.storage?.session) {
    chrome.storage.session.set({ downloadHandoffSeenDownloadIds: [...seenDownloadIds] });
  }
}

function clearUrlWait(id) {
  const waiter = waitingForUrl.get(id);
  if (!waiter) return;
  clearTimeout(waiter.timer);
  waitingForUrl.delete(id);
}

async function latestDownload(download) {
  if (!Number.isInteger(download?.id)) return download;
  const result = await searchDownloads({ id: download.id });
  return result.downloads[0] || download;
}

function promptForConsent(settings, decisionMade) {
  if (decisionMade || settings.downloadHandoffPrompted || consentPromptRequested) return;
  consentPromptRequested = true;
  chrome.storage.local.set({
    downloadHandoffPrompted: true,
    downloadHandoffPromptReason: "download-attempt",
  }, () => chrome.runtime.openOptionsPage());
}

async function firefoxCanTransfer() {
  const permissions = await browser.permissions.getAll();
  const data = permissions.data_collection || [];
  if (data.includes("browsingActivity") && data.includes("websiteActivity")) return true;
  chrome.storage.local.set({
    downloadHandoffEnabled: false,
    downloadHandoffDecisionMade: false,
    downloadHandoffPrompted: false,
    downloadHandoffPromptReason: "permission-missing",
  }, () => chrome.runtime.openOptionsPage());
  return false;
}

function sendNativeDownload(url) {
  return new Promise((resolve) => {
    chrome.runtime.sendNativeMessage(NATIVE_HOST, { url }, (response) => {
      if (chrome.runtime.lastError || response?.ok !== true) {
        resolve({
          ok: false,
          error: chrome.runtime.lastError?.message || response?.error || "Native host unavailable",
        });
        return;
      }
      resolve({ ok: true });
    });
  });
}

function openFirefoxProtocol(url) {
  return new Promise((resolve) => {
    chrome.tabs.create({ url: APP_SCHEME + encodeURIComponent(url), active: true }, () => {
      const error = lastErrorMessage();
      resolve({ ok: !error, error: error || "Could not open Irani IDM" });
    });
  });
}

async function pauseBrowserDownload(download) {
  if (download.paused || download.state === "complete" || download.state === "interrupted") {
    return { ok: download.state !== "complete", alreadyFinished: download.state === "complete" };
  }
  const paused = await callDownloads("pause", download.id);
  if (paused.ok) return { ok: true };
  const latest = await latestDownload(download);
  if (latest?.state === "complete") return { ok: false, alreadyFinished: true };
  // Some streams cannot pause. Continue the handoff and cancel only after IDM accepts.
  return { ok: true, pauseUnsupported: true };
}

async function restoreBrowserDownload(id) {
  const latest = await latestDownload({ id });
  if (!latest || latest.state === "complete" || latest.state === "interrupted") return;
  if (latest.paused) await callDownloads("resume", id);
}

async function discardBrowserDownload(id) {
  await callDownloads("cancel", id);
  await callDownloads("erase", { id });
}

async function transferDownload(download, url) {
  console.info("Irani IDM detected a browser download and is handing it off.");
  const pauseResult = await pauseBrowserDownload(download);
  if (pauseResult.alreadyFinished) {
    console.info("Irani IDM left a browser download in place because it had already finished.");
    return;
  }

  const handoff = isFirefox ? await openFirefoxProtocol(url) : await sendNativeDownload(url);
  if (!handoff.ok) {
    console.warn("Irani IDM could not accept the browser download:", handoff.error);
    await restoreBrowserDownload(download.id);
    return;
  }

  await discardBrowserDownload(download.id);
}

async function handleCreatedDownload(download) {
  if (!download || !Number.isInteger(download.id) || handingOffIds.has(download.id)) return;
  if (download.byExtensionId) return;
  if (isHistoricalDownload(download)) {
    rememberDownload(download.id);
    return;
  }

  const current = await latestDownload(download);
  if (isHistoricalDownload(current)) {
    rememberDownload(current.id);
    return;
  }

  const url = downloadUrl(current);
  if (!url) {
    if (!waitingForUrl.has(current.id)) {
      waitingForUrl.set(current.id, {
        timer: setTimeout(() => {
          waitingForUrl.delete(current.id);
        }, URL_WAIT_MS),
      });
    }
    return;
  }

  clearUrlWait(current.id);
  handingOffIds.add(current.id);
  rememberDownload(current.id);

  const settings = await readLocalSettings();
  const decisionMade = settings.downloadHandoffDecisionMade === true
    || (settings.downloadHandoffDecisionMade === null
      && settings.downloadHandoffConsentVersion >= CONSENT_VERSION
      && settings.downloadHandoffEnabled === true);

  if (!settings.downloadHandoffEnabled) {
    handingOffIds.delete(current.id);
    promptForConsent(settings, decisionMade);
    return;
  }

  try {
    if (isFirefox && !(await firefoxCanTransfer())) {
      handingOffIds.delete(current.id);
      return;
    }
    await transferDownload(current, url);
  } catch (error) {
    console.warn("Irani IDM could not hand off the browser download:", error);
    await restoreBrowserDownload(current.id);
  }
}

function queueOrHandle(download) {
  if (!startupReady) {
    pendingCreatedDownloads.push(download);
    return;
  }
  if (!download || !Number.isInteger(download.id) || seenDownloadIds.has(download.id) || handingOffIds.has(download.id)) {
    if (download && waitingForUrl.has(download.id) && downloadUrl(download)) {
      handleCreatedDownload(download);
    }
    return;
  }
  handleCreatedDownload(download);
}

chrome.downloads.onCreated.addListener(queueOrHandle);

if (chrome.downloads.onDeterminingFilename) {
  chrome.downloads.onDeterminingFilename.addListener((download, suggest) => {
    queueOrHandle(download);
    suggest();
  });
}

if (chrome.downloads.onChanged) {
  chrome.downloads.onChanged.addListener((delta) => {
    if (!waitingForUrl.has(delta.id) && !pendingCreatedDownloads.some((item) => item.id === delta.id)) return;
    searchDownloads({ id: delta.id }).then((result) => {
      if (result.downloads[0]) queueOrHandle(result.downloads[0]);
    });
  });
}

if (!isFirefox) {
  // Chrome can emit onCreated again for download records it restores when the
  // browser starts. Snapshot historical items, but keep fresh in-progress
  // downloads eligible so the click that woke the worker is not swallowed.
  const SESSION_INITIALIZED_KEY = "downloadHandoffSessionInitialized";
  const SEEN_DOWNLOAD_IDS_KEY = "downloadHandoffSeenDownloadIds";

  chrome.runtime.onStartup.addListener(() => {});

  const finishStartup = (downloads = []) => {
    startupReady = true;
    const queued = pendingCreatedDownloads.splice(0);
    const candidates = [...downloads, ...queued];
    const unique = new Map();
    for (const download of candidates) {
      if (Number.isInteger(download?.id) && !unique.has(download.id)) unique.set(download.id, download);
    }
    for (const download of unique.values()) {
      if (isHistoricalDownload(download)) {
        rememberDownload(download.id);
        continue;
      }
      if (seenDownloadIds.has(download.id) || handingOffIds.has(download.id)) continue;
      handleCreatedDownload(download);
    }
  };

  chrome.storage.session.get({
    [SESSION_INITIALIZED_KEY]: false,
    [SEEN_DOWNLOAD_IDS_KEY]: [],
  }, (session) => {
    for (const id of session[SEEN_DOWNLOAD_IDS_KEY] || []) seenDownloadIds.add(id);

    if (session[SESSION_INITIALIZED_KEY]) {
      startupReady = true;
      const queued = pendingCreatedDownloads.splice(0);
      for (const download of queued) queueOrHandle(download);
      return;
    }

    searchDownloads({}).then((result) => {
      if (!result.ok) {
        console.warn("Irani IDM could not inspect Chrome's existing downloads:", result.error);
        finishStartup([]);
        return;
      }
      chrome.storage.session.set({
        [SESSION_INITIALIZED_KEY]: true,
        [SEEN_DOWNLOAD_IDS_KEY]: [...seenDownloadIds],
      }, () => finishStartup(result.downloads));
    });
  });
}

if (isFirefox && browser.permissions?.onRemoved) {
  browser.permissions.onRemoved.addListener((removed) => {
    const data = removed.data_collection || [];
    if (data.includes("browsingActivity") || data.includes("websiteActivity")) {
      chrome.storage.local.get({ downloadHandoffEnabled: false }, ({ downloadHandoffEnabled }) => {
        if (!downloadHandoffEnabled) return;
        chrome.storage.local.set({
          downloadHandoffEnabled: false,
          downloadHandoffDecisionMade: false,
          downloadHandoffPrompted: false,
          downloadHandoffPromptReason: "permission-missing",
        });
      });
    }
  });
}

chrome.runtime.onInstalled.addListener((details) => {
  if (details.reason === "install") {
    chrome.runtime.openOptionsPage();
    return;
  }
  if (details.reason !== "update") return;

  chrome.storage.local.get({ downloadHandoffEnabled: false, downloadHandoffConsentVersion: 0 }, (settings) => {
    if (settings.downloadHandoffConsentVersion >= CONSENT_VERSION) return;
    const resetConsent = () => chrome.storage.local.set({
      downloadHandoffEnabled: false,
      downloadHandoffConsentVersion: CONSENT_VERSION,
      downloadHandoffDecisionMade: false,
      downloadHandoffPrompted: false,
      downloadHandoffPromptReason: null,
    }, () => chrome.runtime.openOptionsPage());

    if (isFirefox) {
      browser.permissions.remove({ data_collection: ["browsingActivity", "websiteActivity"] })
        .catch(() => {})
        .finally(resetConsent);
    } else {
      resetConsent();
    }
  });
});
