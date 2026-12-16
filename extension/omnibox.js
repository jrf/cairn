// Address-bar search (`c` then a space). Kept apart from the listeners in
// background.js so the logic can be tested from an extension page.

import { ask, isSaveable } from "./cairn.js";

/** Rows shown under the address bar, the first one included. */
export const SUGGESTIONS = 8;

/**
 * What to show for `text`: the first row (`description`, opened by plain
 * Enter), the rows under it, and the bookmark the first row stands for.
 */
export async function omniboxSuggestions(text) {
  let reply;
  try {
    reply = await ask({ type: "search", query: text, limit: SUGGESTIONS });
  } catch (error) {
    return { top: null, description: escapeXml(error.message), suggestions: [] };
  }
  const [top, ...rest] = reply.results;
  const query = text.trim();
  let description = "Search cairn";
  if (top) description = describeHit(top);
  else if (query) description = `No bookmarks match ${matched(query)}`;
  return {
    top: top || null,
    description,
    suggestions: rest.map((hit) => ({ content: hit.url, description: describeHit(hit) })),
  };
}

/**
 * The URL to open when Enter is pressed. A picked row arrives as its URL;
 * the first row arrives as the typed words, meaning "the best match". With
 * no match, open the search page so the words can be refined.
 */
export async function omniboxTarget(text, top) {
  if (isSaveable(text)) return text;
  if (top) return top.url;
  if (text.trim()) {
    const reply = await ask({ type: "search", query: text, limit: 1 }).catch(() => null);
    const hit = reply && reply.results[0];
    if (hit) return hit.url;
  }
  return chrome.runtime.getURL(`search.html?tab&q=${encodeURIComponent(text)}`);
}

/**
 * Chrome reads address-bar descriptions as XML with `<match>` and `<dim>`;
 * Firefox shows them as plain text, tags and all.
 */
export const MARKUP = !String(globalThis.location && location.protocol).startsWith("moz-");

/** One row: the title, then site and tags dimmed. */
export function describeHit(hit, markup = MARKUP) {
  const extra = [hit.site, ...hit.tags.map((t) => `#${t}`)].filter(Boolean).join("  ");
  const title = escapeXml(hit.title || hit.url, markup);
  if (!extra) return title;
  const rest = escapeXml(extra, markup);
  return markup ? `${title}  <dim>${rest}</dim>` : `${title}  —  ${rest}`;
}

/** Wrap `text` as the address bar highlights a match. */
export function matched(text, markup = MARKUP) {
  const safe = escapeXml(text, markup);
  return markup ? `<match>${safe}</match>` : `“${safe}”`;
}

/** Chrome reads descriptions as XML; plain text needs no escaping. */
export function escapeXml(text, markup = MARKUP) {
  if (!markup) return String(text);
  return String(text).replace(
    /[&<>"']/g,
    (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&apos;" })[c],
  );
}
