// Background worker: marks the toolbar icon when the current page is
// already in cairn, handles the save and search shortcuts, and answers
// address-bar searches (`c` then a space).

import { ask, describeTab, isSaveable } from "./cairn.js";
import { omniboxSuggestions, omniboxTarget } from "./omnibox.js";

const SAVED_COLOUR = "#4fd6be";
const ERROR_COLOUR = "#ff757f";

/** Show ✓ on the icon for tabs whose page is saved. */
async function refreshBadge(tabId, url) {
  if (!isSaveable(url)) {
    await setBadge(tabId, "", "Save to cairn (only web pages can be saved)");
    return;
  }
  try {
    const reply = await ask({ type: "lookup", url });
    // The tab may have moved on while cairn answered; don't mark the
    // new page with the old page's state.
    const tab = await chrome.tabs.get(tabId).catch(() => null);
    if (!tab || tab.url !== url) return;
    if (reply.bookmark) {
      await setBadge(tabId, "✓", `Saved in cairn: ${reply.bookmark.title}`, SAVED_COLOUR);
    } else {
      await setBadge(tabId, "", "Save to cairn");
    }
  } catch {
    // cairn missing or not set up: leave the icon plain. The popup
    // explains the problem when it is opened.
    await setBadge(tabId, "", "Save to cairn");
  }
}

async function setBadge(tabId, text, title, colour) {
  try {
    await chrome.action.setBadgeText({ tabId, text });
    if (colour) await chrome.action.setBadgeBackgroundColor({ tabId, color: colour });
    await chrome.action.setTitle({ tabId, title });
  } catch {
    // The tab closed in the meantime.
  }
}

/** Tabs that were open before the worker started (install, browser start). */
async function refreshVisibleTabs() {
  const tabs = await chrome.tabs.query({ active: true });
  await Promise.all(tabs.map((tab) => refreshBadge(tab.id, tab.url)));
}

chrome.runtime.onInstalled.addListener(refreshVisibleTabs);
chrome.runtime.onStartup.addListener(refreshVisibleTabs);

chrome.tabs.onActivated.addListener(async ({ tabId }) => {
  const tab = await chrome.tabs.get(tabId).catch(() => null);
  if (tab) refreshBadge(tab.id, tab.url);
});

chrome.tabs.onUpdated.addListener((tabId, change, tab) => {
  if (change.status === "complete" || change.url) refreshBadge(tabId, tab.url);
});

// The popup reports saves and deletes so the icon updates immediately.
chrome.runtime.onMessage.addListener((message) => {
  if (message && message.type === "refresh-badge") {
    refreshBadge(message.tabId, message.url);
  }
  // Edits made just before the popup closed. The popup may be gone before
  // cairn answers (Firefox removes it at once), so the worker sends them.
  if (message && message.type === "save-edits" && message.update) {
    ask(message.update)
      .catch(() => {})
      .finally(() => {
        if (message.tabId) refreshBadge(message.tabId, message.url);
      });
  }
});

chrome.commands.onCommand.addListener(async (command, tab) => {
  if (command !== "quick-save" || !tab) return;
  if (!isSaveable(tab.url)) {
    await flash(tab, "!", "Only web pages can be saved", ERROR_COLOUR);
    return;
  }
  try {
    const page = await describeTab(tab);
    const reply = await ask({ type: "save", ...page });
    const verb = reply.created ? "Saved" : "Already saved";
    await setBadge(tab.id, "✓", `${verb} in cairn: ${reply.bookmark.title}`, SAVED_COLOUR);
  } catch (error) {
    await flash(tab, "!", error.message, ERROR_COLOUR);
  }
});

/** Show a problem on the icon for a few seconds, then the normal state. */
async function flash(tab, text, title, colour) {
  await setBadge(tab.id, text, title, colour);
  setTimeout(() => refreshBadge(tab.id, tab.url).catch(() => {}), 4000);
}

// --- Search ---------------------------------------------------------------

// The "search" shortcut opens the toolbar popup on the search page instead
// of the save page.
chrome.commands.onCommand.addListener(async (command, tab) => {
  if (command !== "search") return;
  await chrome.action.setPopup({ popup: "search.html" });
  try {
    await chrome.action.openPopup(tab ? { windowId: tab.windowId } : {});
  } catch {
    // No focused window to show a popup in: use a tab instead.
    await chrome.tabs.create({ url: chrome.runtime.getURL("search.html?tab") });
  } finally {
    await chrome.action.setPopup({ popup: "popup.html" });
  }
});

// Address bar: type `c`, a space, then search words.
let omniboxSequence = 0;
let omniboxTop = null; // best match for what is typed right now

chrome.omnibox.setDefaultSuggestion({ description: "Search cairn" });

chrome.omnibox.onInputStarted.addListener(() => {
  omniboxTop = null;
});

chrome.omnibox.onInputChanged.addListener(async (text, suggest) => {
  const sequence = ++omniboxSequence;
  const answer = await omniboxSuggestions(text);
  if (sequence !== omniboxSequence) return; // a newer keystroke won
  omniboxTop = answer.top;
  chrome.omnibox.setDefaultSuggestion({ description: answer.description });
  suggest(answer.suggestions);
});

chrome.omnibox.onInputEntered.addListener(async (text, disposition) => {
  const url = await omniboxTarget(text, omniboxTop);
  if (disposition === "currentTab") {
    const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
    if (tab) {
      await chrome.tabs.update(tab.id, { url });
      return;
    }
  }
  await chrome.tabs.create({ url, active: disposition !== "newBackgroundTab" });
});
