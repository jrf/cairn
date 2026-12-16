// Talking to the `cairn` program on this computer, shared by the popup and
// the background worker. Chrome starts cairn for each message (native
// messaging) and passes the request on stdin; cairn writes one reply.

import { readPage } from "./page.js";

export const HOST = "com.cairn.bookmarks";

/** Send one request to cairn. Resolves to its reply, or throws an Error. */
export async function ask(request) {
  let reply;
  try {
    reply = await chrome.runtime.sendNativeMessage(HOST, request);
  } catch (error) {
    throw new Error(explain(error));
  }
  if (!reply) throw new Error("cairn sent no reply.");
  if (reply.ok === false) throw new Error(reply.error || "cairn reported an error.");
  return reply;
}

function explain(error) {
  const message = String((error && error.message) || error);
  if (/not found|not exist|forbidden/i.test(message)) {
    return "cairn is not connected to this browser. Run `cairn browser install` in a terminal, then try again.";
  }
  if (/exited|disconnected/i.test(message)) {
    return "cairn stopped unexpectedly. Check that `cairn` runs in a terminal.";
  }
  return message;
}

/** Only ordinary web pages can be bookmarked. */
export function isSaveable(url) {
  return /^https?:\/\//i.test(url || "");
}

/**
 * The current tab's URL and title, plus whatever the page can tell us.
 * Reading the page can fail (Chrome Web Store, PDF viewer, a page still
 * loading); the URL and tab title are enough to save it anyway.
 */
export async function describeTab(tab) {
  const page = { title: tab.title || null };
  try {
    const [result] = await chrome.scripting.executeScript({
      target: { tabId: tab.id },
      func: readPage,
    });
    Object.assign(page, stripEmpty(result && result.result));
  } catch {
    // Not allowed to read this page; save with what the tab tells us.
  }
  return { url: tab.url, ...page };
}

function stripEmpty(object) {
  const out = {};
  for (const [key, value] of Object.entries(object || {})) {
    if (value !== null && value !== undefined && value !== "" &&
        !(Array.isArray(value) && value.length === 0)) {
      out[key] = value;
    }
  }
  return out;
}
