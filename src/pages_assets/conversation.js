/**
 * cass Archive Conversation Viewer
 *
 * Displays conversation messages with markdown rendering and syntax highlighting.
 * CSP-safe: No inline styles or eval-based rendering.
 * Uses virtual scrolling for long conversations with 50+ messages.
 */

import {
  createAttachmentElement,
  getMessageAttachments,
  initAttachments,
  reset as resetAttachments,
} from "./attachments.js";
import {
  ConversationMessageSource,
  checkMemoryPressure,
  getConversation,
  getMemoryUsage,
  queryAll,
} from "./database.js";
import { copyTextToClipboard } from "./share.js";
import { VariableHeightVirtualList } from "./virtual-list.js";

// Virtual scrolling configuration
const VIRTUAL_CONFIG = {
  MESSAGE_THRESHOLD: 50, // Use virtual scrolling above this message count
  ESTIMATED_MESSAGE_HEIGHT: 150, // Estimated average message height
  OVERSCAN: 3, // Extra items to render above/below viewport
};

// Memory management configuration
const MEMORY_CONFIG = {
  MAX_LOADED_CONVERSATIONS: 5, // Maximum conversations to keep in memory
  MEMORY_CHECK_INTERVAL: 30000, // Check memory every 30 seconds
  MEMORY_WARNING_THRESHOLD: 80, // Warn at 80% memory usage
};

// LRU cache for loaded conversations
const loadedConversations = new Map();
let memoryCheckIntervalId = null;

// DOMPurify configuration for XSS prevention
const SANITIZE_CONFIG = {
  ALLOWED_TAGS: [
    "p",
    "br",
    "strong",
    "em",
    "b",
    "i",
    "code",
    "pre",
    "ul",
    "ol",
    "li",
    "a",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "blockquote",
    "mark",
    "span",
    "table",
    "thead",
    "tbody",
    "tr",
    "th",
    "td",
    "hr",
    "del",
    "sup",
    "sub",
  ],
  ALLOWED_ATTR: ["href", "title", "class", "data-language", "id", "name"],
  ALLOW_DATA_ATTR: false,
  FORBID_TAGS: ["script", "style", "iframe", "object", "embed", "form", "input"],
  FORBID_ATTR: ["onerror", "onclick", "onload", "onmouseover", "style"],
};
const ALLOWED_TAGS = new Set(SANITIZE_CONFIG.ALLOWED_TAGS);
const ALLOWED_ATTR = new Set([...SANITIZE_CONFIG.ALLOWED_ATTR, "target", "rel"]);
const FORBID_TAGS = new Set(SANITIZE_CONFIG.FORBID_TAGS);
const FORBID_ATTR = new Set(SANITIZE_CONFIG.FORBID_ATTR);

// Module state
let currentConversation = null;
let currentMessages = [];
let onBack = null;
let messageVirtualList = null; // Virtual list for long conversations
let attachmentState = createAttachmentState();
let activeConversationLoadId = 0;
let documentKeydownHandler = null;
let copyFeedbackTimeoutId = null;

// DOM element references
const elements = {
  container: null,
  header: null,
  messagesList: null,
};

/**
 * Initialize the conversation viewer
 * @param {HTMLElement} container - Container element
 * @param {Function} backCallback - Callback when back button is clicked
 */
export function initConversationViewer(container, backCallback) {
  elements.container = container;
  onBack = backCallback;
  window.removeEventListener("cass:lock", cleanupConversationViewer);
  window.addEventListener("cass:lock", cleanupConversationViewer);
}

/**
 * Load and display a conversation with LRU caching
 * @param {number} conversationId - Conversation ID
 * @param {number|null} highlightMessageId - Message ID to highlight/scroll to
 */
export async function loadConversation(conversationId, highlightMessageId = null) {
  cancelConversationCopy();
  const loadId = ++activeConversationLoadId;
  try {
    let conversation;
    let messages;

    // Check if conversation is already in cache
    if (loadedConversations.has(conversationId)) {
      const cached = loadedConversations.get(conversationId);
      // Move to end of map (most recently used)
      loadedConversations.delete(conversationId);
      loadedConversations.set(conversationId, cached);
      conversation = cached.conversation;
      messages = cached.messages;
      console.debug(`[Conversation] Using cached conversation ${conversationId}`);
    } else {
      // Unload oldest conversation if at limit
      if (loadedConversations.size >= MEMORY_CONFIG.MAX_LOADED_CONVERSATIONS) {
        unloadOldestConversation();
      }

      // Load conversation metadata
      conversation = getConversation(conversationId);

      if (!conversation) {
        if (loadId === activeConversationLoadId) {
          teardownDocumentListeners();
          destroyVirtualList();
          currentConversation = null;
          currentMessages = [];
          showError("Conversation not found");
        }
        return;
      }

      // Read only the count now; the virtual renderer fetches visible
      // bodies on demand through a bounded cache, not a whole transcript.
      messages = new ConversationMessageSource(conversationId);
      conversation = { ...conversation, message_count: messages.length };

      // Cache the loaded data
      loadedConversations.set(conversationId, {
        conversation,
        messages,
        loadedAt: Date.now(),
      });
      console.debug(
        `[Conversation] Loaded and cached conversation ${conversationId} (cache size: ${loadedConversations.size})`,
      );
    }

    // Check memory pressure
    if (checkMemoryPressure()) {
      showMemoryWarning();
    }

    await ensureAttachmentsReady(loadId);

    if (loadId !== activeConversationLoadId) {
      return;
    }

    currentConversation = conversation;
    currentMessages = messages;

    // Render the view
    render(conversation, messages, highlightMessageId);
  } catch (error) {
    if (loadId !== activeConversationLoadId) {
      return;
    }

    console.error(`[Conversation] Failed to load conversation ${conversationId}:`, error);
    loadedConversations.get(conversationId)?.messages.dispose();
    loadedConversations.delete(conversationId);
    teardownDocumentListeners();
    destroyVirtualList();
    currentConversation = null;
    currentMessages = [];
    showError("Failed to load conversation");
  }
}

function createAttachmentState() {
  return {
    ready: false,
    available: false,
    dek: null,
    exportId: null,
  };
}

async function ensureAttachmentsReady(loadId = activeConversationLoadId) {
  const state = attachmentState;

  if (state.ready) {
    return state.available;
  }

  const session = window.cassSession;
  const dekBase64 = session?.dek;
  const exportIdBase64 = session?.config?.export_id;

  if (!dekBase64 || !exportIdBase64) {
    if (state === attachmentState && loadId === activeConversationLoadId) {
      state.ready = true;
      state.available = false;
    }
    return false;
  }

  try {
    // Keep the decoded key under the viewer lifecycle even while the manifest
    // is loading, so teardown can wipe the same bytes used by pending work.
    state.dek ??= base64ToBytes(dekBase64);
    state.exportId ??= base64ToBytes(exportIdBase64);
    const manifest = await initAttachments(state.dek, state.exportId);

    if (state !== attachmentState || loadId !== activeConversationLoadId) {
      return false;
    }

    state.available = Boolean(manifest?.entries?.length);
    state.ready = true;
    return state.available;
  } catch (error) {
    if (state !== attachmentState || loadId !== activeConversationLoadId) {
      return false;
    }
    if (error?.code === "ATTACHMENT_REQUEST_INVALIDATED") {
      return false;
    }
    console.warn("[Conversation] Attachment manifest unavailable:", error);
    state.ready = false;
    state.available = false;
    return false;
  }
}

/**
 * Render the conversation view
 * Uses virtual scrolling for long conversations (> MESSAGE_THRESHOLD)
 */
function render(conv, messages, highlightId) {
  // Clean up previous virtual list
  destroyVirtualList();

  const formattedDate = formatDate(conv.started_at);
  const duration = conv.ended_at ? formatDuration(conv.ended_at - conv.started_at) : null;
  const useVirtualScrolling = messages.length > VIRTUAL_CONFIG.MESSAGE_THRESHOLD;

  elements.container.innerHTML = `
        <div class="conversation-container">
            <header class="conversation-header">
                <button id="back-btn" type="button" class="back-btn" aria-label="Back to search">
                    ←
                </button>
                <div class="conversation-title">
                    <h2>${escapeHtml(conv.title || "Untitled conversation")}</h2>
                    <div class="meta">
                        <span class="conv-agent">${escapeHtml(formatAgentName(conv.agent))}</span>
                        <span class="conv-date">${escapeHtml(formattedDate)}</span>
                        ${duration ? `<span class="conv-duration">${escapeHtml(duration)}</span>` : ""}
                        <span class="conv-count">${conv.message_count} message${conv.message_count !== 1 ? "s" : ""}</span>
                        ${useVirtualScrolling ? '<span class="virtual-indicator" title="Virtual scrolling enabled for performance">⚡</span>' : ""}
                    </div>
                </div>
                <div class="conversation-actions">
                    <button id="copy-btn" type="button" class="btn btn-small" aria-label="Copy conversation">
                        📋 Copy
                    </button>
                </div>
            </header>

            ${
              conv.workspace
                ? `
                <div class="conversation-workspace">
                    <span class="workspace-label">Workspace:</span>
                    <code>${escapeHtml(conv.workspace)}</code>
                </div>
            `
                : ""
            }

            <div class="messages-list ${useVirtualScrolling ? "virtual-messages" : ""}" id="messages-list">
            </div>
        </div>
    `;

  // Cache element references
  elements.header = elements.container.querySelector(".conversation-header");
  elements.messagesList = document.getElementById("messages-list");

  // Render messages (virtual or direct)
  if (useVirtualScrolling) {
    renderVirtualMessages(messages, highlightId);
  } else {
    renderDirectMessages(messages, highlightId);
  }

  // Set up event listeners
  setupEventListeners();

  // Scroll to highlighted message (for direct rendering)
  if (highlightId && !useVirtualScrolling) {
    scrollToMessage(highlightId);
  }
}

/**
 * Render messages using virtual scrolling
 * @private
 */
function renderVirtualMessages(messages, highlightId) {
  const loadId = activeConversationLoadId;
  // Set up container for virtual scrolling
  elements.messagesList.style.height = "calc(100vh - 200px)";
  elements.messagesList.style.minHeight = "400px";
  elements.messagesList.style.overflow = "auto";

  // Create virtual list
  messageVirtualList = new VariableHeightVirtualList({
    container: elements.messagesList,
    totalCount: messages.length,
    estimatedItemHeight: VIRTUAL_CONFIG.ESTIMATED_MESSAGE_HEIGHT,
    renderItem: (index) => {
      if (loadId !== activeConversationLoadId) {
        return document.createElement("span");
      }
      try {
        const message = messages.get(index);
        return createMessageElement(message, index, message.id === highlightId);
      } catch (error) {
        console.error("[Conversation] Failed to read message:", error);
        const notice = document.createElement("article");
        notice.className = "message message-error";
        notice.setAttribute("role", "alert");
        notice.textContent = "Unable to load this message. Reopen the conversation to retry.";
        return notice;
      }
    },
    overscan: VIRTUAL_CONFIG.OVERSCAN,
  });

  console.debug(`[Conversation] Using virtual scrolling for ${messages.length} messages`);

  // Scroll to highlighted message if specified
  if (highlightId) {
    const highlightIndex = messages.indexOfId(highlightId);
    if (highlightIndex >= 0) {
      const list = messageVirtualList;
      setTimeout(() => {
        if (loadId === activeConversationLoadId && list === messageVirtualList) {
          list.scrollToIndex(highlightIndex, "center");
        }
      }, 100);
    }
  }
}

/**
 * Render messages directly (for short conversations)
 * @private
 */
function renderDirectMessages(messages, highlightId) {
  const html = messages.map((msg, idx) => renderMessage(msg, idx, msg.id === highlightId)).join("");
  elements.messagesList.innerHTML = html;
  hydrateDirectMessageAttachments(messages);

  // Apply syntax highlighting
  applySyntaxHighlighting();
}

/**
 * Create a message element (for virtual list)
 * @private
 */
function createMessageElement(message, index, isHighlighted = false) {
  const roleClass = message.role === "user" ? "user" : "assistant";
  const highlightClass = isHighlighted ? "highlighted" : "";
  const time = message.created_at ? formatTime(message.created_at) : "";

  // Render markdown content
  const renderedContent = renderMarkdown(message.content);

  const article = document.createElement("article");
  article.className = `message ${roleClass} ${highlightClass}`;
  article.id = `message-${message.id}`;
  article.dataset.messageId = message.id;

  article.innerHTML = `
        <header class="message-header">
            <span class="message-role ${roleClass}">
                ${roleClass === "user" ? "👤 User" : "🤖 Assistant"}
            </span>
            ${message.model ? `<span class="message-model">${escapeHtml(message.model)}</span>` : ""}
            <span class="message-time">${escapeHtml(time)}</span>
        </header>
        <div class="message-content">
            ${renderedContent}
        </div>
    `;

  appendAttachmentsToMessage(article, message);

  // Apply syntax highlighting after element is created
  requestAnimationFrame(() => {
    highlightCodeInElement(article);
  });

  return article;
}

/**
 * Apply syntax highlighting to code blocks in a specific element
 * @private
 */
function highlightCodeInElement(element) {
  if (typeof window.Prism !== "undefined") {
    const codeBlocks = element.querySelectorAll("pre code[data-language]");
    codeBlocks.forEach((block) => {
      const lang = block.dataset.language;
      if (window.Prism.languages[lang]) {
        block.innerHTML = window.Prism.highlight(
          block.textContent,
          window.Prism.languages[lang],
          lang,
        );
        block.parentElement.classList.add(`language-${lang}`);
      }
    });
  }
}

/**
 * Destroy virtual list if it exists
 * @private
 */
function destroyVirtualList() {
  if (messageVirtualList) {
    messageVirtualList.destroy();
    messageVirtualList = null;
  }
}

/**
 * Render a single message
 */
function renderMessage(message, index, isHighlighted = false) {
  const roleClass = message.role === "user" ? "user" : "assistant";
  const highlightClass = isHighlighted ? "highlighted" : "";
  const time = message.created_at ? formatTime(message.created_at) : "";

  // Render markdown content
  const renderedContent = renderMarkdown(message.content);

  return `
        <article
            class="message ${roleClass} ${highlightClass}"
            id="message-${message.id}"
            data-message-id="${message.id}"
        >
            <header class="message-header">
                <span class="message-role ${roleClass}">
                    ${roleClass === "user" ? "👤 User" : "🤖 Assistant"}
                </span>
                ${message.model ? `<span class="message-model">${escapeHtml(message.model)}</span>` : ""}
                <span class="message-time">${escapeHtml(time)}</span>
            </header>
            <div class="message-content">
                ${renderedContent}
            </div>
        </article>
    `;
}

function hydrateDirectMessageAttachments(messages) {
  if (!attachmentState.available) {
    return;
  }

  const byId = new Map(messages.map((message) => [String(message.id), message]));
  const renderedMessages = elements.messagesList.querySelectorAll(".message[data-message-id]");

  renderedMessages.forEach((messageElement) => {
    const message = byId.get(messageElement.dataset.messageId);
    if (message) {
      appendAttachmentsToMessage(messageElement, message);
    }
  });
}

function appendAttachmentsToMessage(messageElement, message) {
  if (!attachmentState.available) {
    return;
  }

  const attachments = getMessageAttachments(message.id);
  if (!attachments.length) {
    return;
  }

  const contentElement = messageElement.querySelector(".message-content");
  if (!contentElement || contentElement.querySelector(".message-attachments")) {
    return;
  }

  const attachmentsContainer = document.createElement("div");
  attachmentsContainer.className = "message-attachments";

  const label = document.createElement("div");
  label.className = "message-attachments-label";
  label.textContent = attachments.length === 1 ? "Attachment" : "Attachments";
  attachmentsContainer.appendChild(label);

  attachments.forEach((entry) => {
    attachmentsContainer.appendChild(
      createAttachmentElement(entry, attachmentState.dek, attachmentState.exportId),
    );
  });

  contentElement.appendChild(attachmentsContainer);
}

/**
 * Set up event listeners
 */
function setupEventListeners() {
  teardownDocumentListeners();

  // Back button
  const backBtn = document.getElementById("back-btn");
  backBtn?.addEventListener("click", () => {
    if (onBack) {
      onBack();
    }
  });

  // Copy button
  const copyBtn = document.getElementById("copy-btn");
  const copyLoadId = activeConversationLoadId;
  copyBtn?.addEventListener("click", () => {
    // A new load can await attachments while the previous DOM still exists.
    // Do not assign that old button's transcript to the new load generation.
    if (copyLoadId === activeConversationLoadId) copyConversation();
  });

  // Escape key to go back
  documentKeydownHandler = (e) => {
    if (e.key === "Escape" && onBack) {
      onBack();
    }
  };
  document.addEventListener("keydown", documentKeydownHandler);
}

function teardownDocumentListeners() {
  if (copyFeedbackTimeoutId !== null) {
    clearTimeout(copyFeedbackTimeoutId);
    copyFeedbackTimeoutId = null;
  }
  if (documentKeydownHandler) {
    document.removeEventListener("keydown", documentKeydownHandler);
    documentKeydownHandler = null;
  }
}

/**
 * Render markdown content (simple implementation)
 * Falls back to plain text if marked.js is not available
 */
function renderMarkdown(content) {
  if (!content) return "";

  // Check if marked is available
  if (typeof window.marked !== "undefined") {
    try {
      const html = window.marked.parse(content);
      return sanitizeHtml(html);
    } catch (error) {
      console.warn("[Conversation] Markdown rendering failed:", error);
    }
  }

  // Fallback: simple markdown-like rendering
  return sanitizeHtml(simpleMarkdown(content));
}

function base64ToBytes(base64) {
  const binary = atob(base64);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) {
    bytes[i] = binary.charCodeAt(i);
  }
  return bytes;
}

export function sanitizeDestinationUrl(value) {
  const url = typeof value === "string" ? value.trim() : String(value ?? "").trim();
  const normalized = Array.from(url)
    .filter((ch) => !/\s/.test(ch) && !/[\u0000-\u001F\u007F]/.test(ch))
    .join("")
    .toLowerCase();

  if (
    normalized.startsWith("javascript:") ||
    normalized.startsWith("vbscript:") ||
    normalized.startsWith("data:")
  ) {
    return "#";
  }

  return url;
}

/**
 * Simple markdown-like rendering (fallback)
 */
function simpleMarkdown(text) {
  // Escape HTML first
  let html = escapeHtml(text);

  // Code blocks
  html = html.replace(/```(\w*)\n?([\s\S]*?)```/g, (_, lang, code) => {
    const langClass = lang ? ` data-language="${lang}"` : "";
    return `<pre><code${langClass}>${code.trim()}</code></pre>`;
  });

  // Inline code
  html = html.replace(/`([^`]+)`/g, "<code>$1</code>");

  // Bold
  html = html.replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>");
  html = html.replace(/__([^_]+)__/g, "<strong>$1</strong>");

  // Italic
  html = html.replace(/\*([^*]+)\*/g, "<em>$1</em>");
  html = html.replace(/_([^_]+)_/g, "<em>$1</em>");

  // Headers
  html = html.replace(/^### (.+)$/gm, "<h3>$1</h3>");
  html = html.replace(/^## (.+)$/gm, "<h2>$1</h2>");
  html = html.replace(/^# (.+)$/gm, "<h1>$1</h1>");

  // Links
  html = html.replace(/\[([^\]]+)\]\(([^)]+)\)/g, (_, label, href) => {
    const safeHref = escapeHtml(sanitizeDestinationUrl(href));
    return `<a href="${safeHref}" target="_blank" rel="noopener noreferrer">${label}</a>`;
  });

  // Line breaks
  html = html.replace(/\n\n/g, "</p><p>");
  html = `<p>${html}</p>`;

  // Clean up empty paragraphs
  html = html.replace(/<p>\s*<\/p>/g, "");
  html = html.replace(/<p>(<h[1-6]>)/g, "$1");
  html = html.replace(/(<\/h[1-6]>)<\/p>/g, "$1");
  html = html.replace(/<p>(<pre>)/g, "$1");
  html = html.replace(/(<\/pre>)<\/p>/g, "$1");

  return html;
}

/**
 * Sanitize HTML to prevent XSS
 */
function sanitizeHtml(html) {
  // Check if DOMPurify is available
  if (typeof window.DOMPurify !== "undefined") {
    return window.DOMPurify.sanitize(html, SANITIZE_CONFIG);
  }

  // Fallback: create a document fragment and extract text/safe elements
  const template = document.createElement("template");
  template.innerHTML = html;

  const allElements = Array.from(template.content.querySelectorAll("*"));
  allElements.forEach((el) => {
    const tag = el.tagName.toLowerCase();
    if (FORBID_TAGS.has(tag)) {
      el.remove();
      return;
    }

    if (!ALLOWED_TAGS.has(tag)) {
      el.replaceWith(...Array.from(el.childNodes));
      return;
    }

    Array.from(el.attributes).forEach((attr) => {
      const name = attr.name.toLowerCase();
      if (name.startsWith("on") || FORBID_ATTR.has(name) || !ALLOWED_ATTR.has(name)) {
        el.removeAttribute(attr.name);
        return;
      }

      if (name === "href") {
        el.setAttribute("href", sanitizeDestinationUrl(attr.value));
      }
    });

    if (tag === "a") {
      el.setAttribute("target", "_blank");
      el.setAttribute("rel", "noopener noreferrer");
    }
  });

  return template.innerHTML;
}

/**
 * Apply syntax highlighting to code blocks
 */
function applySyntaxHighlighting() {
  // Check if Prism is available
  if (typeof window.Prism !== "undefined") {
    const codeBlocks = elements.container.querySelectorAll("pre code[data-language]");
    codeBlocks.forEach((block) => {
      const lang = block.dataset.language;
      if (window.Prism.languages[lang]) {
        block.innerHTML = window.Prism.highlight(
          block.textContent,
          window.Prism.languages[lang],
          lang,
        );
        block.parentElement.classList.add(`language-${lang}`);
      }
    });
  }
}

/**
 * Scroll to a specific message
 */
function scrollToMessage(messageId) {
  const loadId = activeConversationLoadId;
  setTimeout(() => {
    if (loadId !== activeConversationLoadId) {
      return;
    }
    const messageEl = document.getElementById(`message-${messageId}`);
    if (messageEl) {
      messageEl.scrollIntoView({ behavior: "smooth", block: "center" });
      messageEl.classList.add("highlight-flash");
      setTimeout(() => {
        messageEl.classList.remove("highlight-flash");
      }, 2000);
    }
  }, 100);
}

// Copy is all-or-error: never label a truncated transcript as a complete copy.
// These limits bound hydrated text and formatting, not SQLite work for a single
// huge value, total WASM memory, or copies retained by the browser/OS clipboard.
const COPY_MAX_BYTES = 8 * 1024 * 1024;
const COPY_MAX_MESSAGES = 100_000;
let activeCopy = null;
let readyCopy = null;

function cancelConversationCopy() {
  const previous = activeCopy;
  activeCopy = null;
  readyCopy = null;
  // Invalidate producers too: clearing only readyCopy lets an in-flight
  // preparation or late permission rejection repopulate the plaintext cache.
  // Release our wait even if the browser never settles its permission prompt.
  // This cannot retract data already supplied to a native clipboard request.
  previous?.cancel();
  if (copyFeedbackTimeoutId !== null) {
    clearTimeout(copyFeedbackTimeoutId);
    copyFeedbackTimeoutId = null;
  }
  const button = document.getElementById("copy-btn");
  if (button) {
    button.disabled = false;
    if (button.dataset.defaultLabel) button.innerHTML = button.dataset.defaultLabel;
  }
}

class ConversationCopyLimit extends Error {
  constructor(message = "Copy limit: 8 MiB") {
    super(message);
  }
}

/** Copy one current view, without concurrent whole-transcript preparations. */
async function copyConversation() {
  if (!currentConversation || activeCopy?.loadId === activeConversationLoadId) return;
  const operation = { loadId: activeConversationLoadId, cancel: null };
  const controller = new AbortController();
  const cancelled = new Promise(resolve => {
    operation.cancel = () => { controller.abort(); resolve(false); };
  });
  const conversation = currentConversation;
  const messages = currentMessages;
  const copyBtn = document.getElementById("copy-btn");
  activeCopy = operation;
  const isCurrent = () => activeCopy === operation && operation.loadId === activeConversationLoadId
    && currentConversation === conversation && currentMessages === messages;
  try {
    if (!messages.length) return;
    if (copyBtn) {
      copyBtn.dataset.defaultLabel ||= copyBtn.innerHTML;
      if (copyFeedbackTimeoutId !== null) {
        clearTimeout(copyFeedbackTimeoutId);
        copyFeedbackTimeoutId = null;
      }
      copyBtn.disabled = true;
      copyBtn.textContent = "Preparing copy…";
    }
    let copied;
    if (readyCopy?.loadId === operation.loadId && readyCopy.conversation === conversation
        && readyCopy.messages === messages) {
      // Legacy fallback requires a NEW user gesture, not an asynchronous
      // execCommand retry after preparation exhausted transient activation.
      const text = readyCopy.text;
      readyCopy = null;
      copied = await Promise.race([
        copyTextToClipboard(text, { isCurrent, signal: controller.signal }), cancelled,
      ]);
    } else {
      readyCopy = null;
      const prepared = formatConversationAsText(conversation, messages, isCurrent);
      let writing = null;
      const clipboard = globalThis.navigator?.clipboard;
      if (typeof clipboard?.write === "function" && typeof globalThis.ClipboardItem === "function") {
        // Start the request synchronously in the click handler. WebKit requires
        // a user gesture; promise-backed ClipboardItem data may arrive later.
        // No transcript bytes are supplied unless preparation AND currency
        // checks succeed. Already-supplied clipboard data cannot be retracted.
        const data = prepared.then(text => {
          if (!isCurrent()) throw new Error("Conversation copy cancelled");
          return new Blob([text], { type: "text/plain" });
        });
        // A constructor/permission failure may leave the browser not observing
        // its data promise. Still handle cancellation/size errors on that path.
        void data.catch(() => {});
        try {
          writing = Promise.resolve(clipboard.write([
            new ClipboardItem({ "text/plain": data }),
          ])).then(() => true, () => false);
        } catch {
          writing = Promise.resolve(false);
        }
      }
      const text = await prepared;
      if (!isCurrent()) return;
      copied = writing ? await Promise.race([writing, cancelled]) : false;
      if (!isCurrent()) return;
      if (!copied) {
        // Keep only this bounded result. Navigation, a new load or archive lock
        // clears it. Never start another clipboard operation without a click.
        readyCopy = { loadId: operation.loadId, conversation, messages, text };
        showCopyFeedback("Ready — click to copy");
        return;
      }
    }
    if (!isCurrent()) return;
    if (!copied) throw new Error("Clipboard copy failed");
    showCopyFeedback("Copied!");
  } catch (error) {
    if (!isCurrent()) return;
    console.error("[Conversation] Copy failed:", error);
    showCopyFeedback(error instanceof ConversationCopyLimit ? error.message : "Copy failed");
  } finally {
    if (isCurrent() && copyBtn) copyBtn.disabled = false;
    if (activeCopy === operation) activeCopy = null;
  }
}

// Both passes use the viewer's NULL-first (idx, id) ordering, with bounded
// keyset windows rather than OFFSET rescans or a transcript-sized ID list.
function readCopyPage(conversationId, cursor, limit, withContent, byteLimit) {
  const ranges = cursor === null ? [["", []]] : cursor.idx === null ? [
    [" AND idx IS NULL AND id > ?", [cursor.id]],
    [" AND idx IS NOT NULL", []],
  ] : [[" AND (idx, id) > (?, ?)", [cursor.idx, cursor.id]]];
  const columns = withContent
    ? `, CASE role WHEN 'user' THEN 'User' WHEN 'assistant' THEN 'Assistant'
         WHEN 'agent' THEN 'Assistant' WHEN 'system' THEN 'System'
         WHEN 'tool' THEN 'Tool' ELSE 'Unknown' END AS copy_role,
         CASE WHEN content IS NULL THEN ''
           WHEN typeof(content) = 'text' AND length(CAST(content AS BLOB)) <= ?
           THEN content ELSE NULL END AS copy_content`
    : ", length(CAST(content AS BLOB)) AS content_bytes, typeof(content) AS content_type";
  const rows = [];
  for (const [condition, parameters] of ranges) {
    if (rows.length === limit) break;
    rows.push(...queryAll(
      `SELECT id, idx${columns} FROM messages WHERE conversation_id = ?${condition}
       ORDER BY idx ASC, id ASC LIMIT ?`,
      [...(withContent ? [byteLimit] : []), conversationId, ...parameters, limit - rows.length],
    ));
  }
  for (const row of rows) {
    if (!Number.isSafeInteger(row.id) || row.id <= 0 ||
        (row.idx !== null && !Number.isSafeInteger(row.idx))) {
      throw new Error("Invalid message identity or ordering in conversation copy");
    }
  }
  return rows;
}

/**
 * Preflight size without hydrating bodies, then format bounded body pages.
 * Yield actual macrotasks between pages so lock/navigation can cancel both
 * passes. The owning message source checks database lifecycle on every page.
 * The readonly export must remain immutable; this is not a writer snapshot.
 */
async function formatConversationAsText(conv, messages, isCurrent = () => true) {
  const check = () => {
    if (!isCurrent()) {
      const error = new Error("Conversation copy cancelled");
      error.name = "AbortError";
      throw error;
    }
    // Accessing length also rejects disposed sources or a replaced database.
    return messages.length;
  };
  const pause = async () => {
    await new Promise(resolve => setTimeout(resolve, 0));
    if (check() !== total) throw new Error("Conversation changed while preparing copy");
  };
  const total = check();
  if (!Number.isSafeInteger(conv.id) || conv.id <= 0 ||
      !Number.isSafeInteger(total) || total < 0) {
    throw new Error("Invalid conversation copy identity or message count");
  }
  if (total > COPY_MAX_MESSAGES) throw new ConversationCopyLimit("Copy limit: 100k messages");
  const metadataUnits = [conv.title, conv.agent, conv.workspace]
    .reduce((sum, value) => sum + (typeof value === "string" ? value.length : 0), 0);
  if (metadataUnits > COPY_MAX_BYTES) throw new ConversationCopyLimit();
  const encoder = new TextEncoder();
  const header = [
    `# ${conv.title || "Untitled conversation"}`,
    `Agent: ${conv.agent}`,
    `Date: ${formatDate(conv.started_at)}`,
    conv.workspace ? `Workspace: ${conv.workspace}` : "",
    "", "---", "",
  ].join("\n");
  let used = encoder.encode(header).byteLength;
  // 32 covers each fixed role label and all per-message separators. This is
  // conservative admission; the exact final UTF-8 length is checked below.
  let estimate = used + total * 32;
  if (estimate > COPY_MAX_BYTES) throw new ConversationCopyLimit();
  await pause();
  for (let visited = 0, cursor = null; visited < total;) {
    const limit = Math.min(128, total - visited);
    const rows = readCopyPage(conv.id, cursor, limit, false, 0);
    if (rows.length !== limit) throw new Error("Conversation changed while measuring copy");
    for (const row of rows) {
      const bytes = row.content_type === "null" ? 0 : row.content_bytes;
      if (!["text", "null"].includes(row.content_type) || !Number.isSafeInteger(bytes) || bytes < 0) {
        throw new Error("Invalid message content in conversation copy");
      }
      estimate += bytes;
      if (estimate > COPY_MAX_BYTES) throw new ConversationCopyLimit();
    }
    cursor = rows.at(-1);
    visited += rows.length;
    await pause();
  }

  const parts = [header];
  try {
    for (let visited = 0, cursor = null; visited < total;) {
      const limit = Math.min(32, total - visited);
      // CASE refuses oversized values BEFORE returning their text to JS, even
      // if a nonstandard caller altered the database after the size pass.
      const rows = readCopyPage(conv.id, cursor, limit, true, COPY_MAX_BYTES - used);
      if (rows.length !== limit) throw new Error("Conversation changed while reading copy");
      for (const row of rows) {
        if (typeof row.copy_content !== "string") throw new ConversationCopyLimit();
        const part = `\n## ${row.copy_role}:\n\n${row.copy_content}\n\n---\n`;
        used += encoder.encode(part).byteLength;
        if (used > COPY_MAX_BYTES) throw new ConversationCopyLimit();
        parts.push(part);
      }
      cursor = rows.at(-1);
      visited += rows.length;
      await pause();
    }
    check();
    return parts.join("");
  } finally {
    // Drop retained references promptly on failure/cancellation. JS strings
    // and clipboard buffers cannot be reliably zeroized by this component.
    parts.length = 0;
  }
}

/**
 * Show copy feedback
 */
function showCopyFeedback(message) {
  const copyBtn = document.getElementById("copy-btn");
  if (copyBtn) {
    if (!copyBtn.dataset.defaultLabel) {
      copyBtn.dataset.defaultLabel = copyBtn.innerHTML;
    }

    if (copyFeedbackTimeoutId !== null) {
      clearTimeout(copyFeedbackTimeoutId);
      copyFeedbackTimeoutId = null;
    }

    const defaultLabel = copyBtn.dataset.defaultLabel;
    copyBtn.innerHTML = message;
    copyFeedbackTimeoutId = window.setTimeout(() => {
      if (copyBtn.isConnected) {
        copyBtn.innerHTML = defaultLabel;
      }
      copyFeedbackTimeoutId = null;
    }, 2000);
  }
}

/**
 * Show error message
 */
function showError(message) {
  elements.container.innerHTML = `
        <div class="conversation-container">
            <div class="conversation-error">
                <span class="error-icon">⚠️</span>
                <p>${escapeHtml(message)}</p>
                <button type="button" class="btn" id="error-back-btn">Go back</button>
            </div>
        </div>
    `;

  // Add CSP-safe event listener (no inline onclick)
  const backBtn = document.getElementById("error-back-btn");
  backBtn?.addEventListener("click", () => {
    if (onBack) {
      onBack();
    } else {
      history.back();
    }
  });
}

/**
 * Format agent name for display
 */
function formatAgentName(agent) {
  if (agent === undefined || agent === null || agent === "") return "Unknown";
  const value = String(agent);
  return value.charAt(0).toUpperCase() + value.slice(1);
}

/**
 * Format timestamp as date string
 */
function formatDate(timestamp) {
  if (!timestamp) return "";

  const date = new Date(timestamp);
  return date.toLocaleDateString(undefined, {
    weekday: "short",
    year: "numeric",
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  });
}

/**
 * Format timestamp as time string
 */
function formatTime(timestamp) {
  if (!timestamp) return "";

  const date = new Date(timestamp);
  return date.toLocaleTimeString(undefined, {
    hour: "2-digit",
    minute: "2-digit",
  });
}

/**
 * Format duration in human-readable format
 */
function formatDuration(ms) {
  if (!ms || ms < 0) return "";

  const seconds = Math.floor(ms / 1000);
  const minutes = Math.floor(seconds / 60);
  const hours = Math.floor(minutes / 60);

  if (hours > 0) {
    return `${hours}h ${minutes % 60}m`;
  }
  if (minutes > 0) {
    return `${minutes}m`;
  }
  return `${seconds}s`;
}

/**
 * Escape HTML special characters
 */
function escapeHtml(text) {
  if (!text) return "";
  const div = document.createElement("div");
  div.textContent = text;
  return div.innerHTML;
}

/**
 * Get current conversation ID
 */
export function getCurrentConversationId() {
  return currentConversation?.id || null;
}

/**
 * Get current conversation data
 */
export function getCurrentConversation() {
  return currentConversation;
}

/**
 * Unload the oldest (least recently used) conversation from cache
 * @private
 */
function unloadOldestConversation() {
  const oldest = loadedConversations.keys().next().value;
  if (oldest !== undefined) {
    loadedConversations.get(oldest).messages.clearCache();
    loadedConversations.delete(oldest);
    console.debug(
      `[Conversation] Unloaded oldest conversation ${oldest} (cache size: ${loadedConversations.size})`,
    );
  }
}

/**
 * Clear old conversations from cache to free memory
 * @param {number} [keepCount=1] - Number of recent conversations to keep
 */
export function clearOldConversations(keepCount = 1) {
  cancelConversationCopy();
  const entries = Array.from(loadedConversations.entries());
  const toRemove = entries.length - keepCount;

  if (toRemove > 0) {
    // Remove oldest entries (first ones in the Map)
    for (let i = 0; i < toRemove; i++) {
      entries[i][1].messages.clearCache();
      loadedConversations.delete(entries[i][0]);
    }
    console.debug(
      `[Conversation] Cleared ${toRemove} old conversations (cache size: ${loadedConversations.size})`,
    );
  }
}

/**
 * Show memory warning banner
 */
function showMemoryWarning() {
  // Check if warning already exists
  if (document.getElementById("memory-warning")) return;

  const usage = getMemoryUsage();
  const percent = usage ? usage.percent.toFixed(1) : "N/A";

  const banner = document.createElement("div");
  banner.id = "memory-warning";
  banner.className = "memory-warning-banner";
  banner.setAttribute("role", "alert");
  banner.innerHTML = `
        <span class="memory-warning-icon" aria-hidden="true">&#x26A0;&#xFE0F;</span>
        <span class="memory-warning-text">Memory usage is high (${percent}%). Consider closing some conversations.</span>
        <button id="memory-clear-btn" type="button" class="btn btn-small memory-clear-btn">
            Clear Cache
        </button>
        <button class="memory-dismiss-btn" type="button" aria-label="Dismiss">&#x2715;</button>
    `;

  // Add to page
  document.body.prepend(banner);

  // Event listeners
  const clearBtn = document.getElementById("memory-clear-btn");
  clearBtn?.addEventListener("click", () => {
    clearOldConversations(1);
    hideMemoryWarning();
  });

  const dismissBtn = banner.querySelector(".memory-dismiss-btn");
  dismissBtn?.addEventListener("click", hideMemoryWarning);
}

/**
 * Hide memory warning banner
 */
function hideMemoryWarning() {
  const banner = document.getElementById("memory-warning");
  if (banner) {
    banner.remove();
  }
}

/**
 * Start periodic memory monitoring
 */
export function startMemoryMonitoring() {
  if (memoryCheckIntervalId) return; // Already running

  memoryCheckIntervalId = setInterval(() => {
    if (checkMemoryPressure()) {
      showMemoryWarning();
    }
  }, MEMORY_CONFIG.MEMORY_CHECK_INTERVAL);

  console.debug("[Conversation] Memory monitoring started");
}

/**
 * Stop periodic memory monitoring
 */
export function stopMemoryMonitoring() {
  if (memoryCheckIntervalId) {
    clearInterval(memoryCheckIntervalId);
    memoryCheckIntervalId = null;
    console.debug("[Conversation] Memory monitoring stopped");
  }
}

/**
 * Get conversation cache statistics
 * @returns {Object} Cache stats
 */
export function getCacheStats() {
  const memory = getMemoryUsage();
  const messageCaches = Array.from(loadedConversations.values(), (entry) =>
    entry.messages.getCacheStats(),
  );
  return {
    cachedCount: loadedConversations.size,
    maxCached: MEMORY_CONFIG.MAX_LOADED_CONVERSATIONS,
    cachedMessageBodies: messageCaches.reduce((sum, cache) => sum + cache.messages, 0),
    cachedTextUnits: messageCaches.reduce((sum, cache) => sum + cache.textUnits, 0),
    memoryUsed: memory?.used || 0,
    memoryLimit: memory?.limit || 0,
    memoryPercent: memory?.percent || 0,
  };
}

/**
 * Clear the viewer
 */
export function clearViewer() {
  cancelConversationCopy();
  activeConversationLoadId += 1;
  // Clean up virtual list
  destroyVirtualList();
  teardownDocumentListeners();

  currentConversation = null;
  currentMessages = [];
  if (elements.container) elements.container.innerHTML = "";
  elements.header = null;
  elements.messagesList = null;
}

// Both the auth lock event and settings-initiated teardown end the archive
// lifetime. Settings removes listeners before its lock event is dispatched.
export function cleanupConversationViewer() {
  window.removeEventListener("cass:lock", cleanupConversationViewer);
  currentMessages.dispose?.();
  for (const cached of loadedConversations.values()) {
    cached.messages.dispose();
  }
  loadedConversations.clear();
  hideMemoryWarning();
  stopMemoryMonitoring();
  clearViewer();
  resetAttachments();
  attachmentState.dek?.fill(0);
  attachmentState = createAttachmentState();
  onBack = null;
  elements.container = null;
}

/**
 * Clear all cached conversations
 */
export function clearAllCache() {
  cancelConversationCopy();
  // An active view may still use its source after a manual cache clear.
  // Clear retained text without disabling scrolling; lock disposes sources.
  currentMessages.clearCache?.();
  for (const cached of loadedConversations.values()) {
    cached.messages.clearCache();
  }
  loadedConversations.clear();
  hideMemoryWarning();
  console.debug("[Conversation] All cached conversations cleared");
}

// Export default
export default {
  initConversationViewer,
  loadConversation,
  getCurrentConversationId,
  getCurrentConversation,
  clearViewer,
  cleanupConversationViewer,
  clearAllCache,
  clearOldConversations,
  getCacheStats,
  startMemoryMonitoring,
  stopMemoryMonitoring,
};
