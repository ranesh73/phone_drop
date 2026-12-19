const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const OPENABLE_EXTS = new Set([
  "png", "jpg", "jpeg", "webp", "gif", "heic", "bmp", "avif",
  "pdf", "txt", "csv", "md", "json",
  "mp3", "mp4", "mov", "wav",
  "docx", "xlsx", "pptx",
]);

function isOpenableFile(filename) {
  if (!filename || filename.includes(":")) return false;
  const trimmed = filename.replace(/[. ]+$/, "");
  const parts = trimmed.split(".");
  if (parts.length < 2) return false;
  return OPENABLE_EXTS.has(parts.pop().toLowerCase());
}

const stage = document.querySelector(".stage");
const orbWrapper = document.getElementById("orbWrapper");
const orb = document.getElementById("orb");
const menu = document.getElementById("menu");
const recentPanel = document.getElementById("recentPanel");
const recentBody = document.getElementById("recentBody");
const qrBody = document.getElementById("qrBody");
const segIndicator = document.getElementById("segIndicator");
const connDot = document.getElementById("connDot");
const tabRecent = document.getElementById("tabRecent");
const tabQr = document.getElementById("tabQr");
const recentList = document.getElementById("recentList");
const qrBox = document.getElementById("qrBox");
const uploadLabel = document.getElementById("uploadLabel");
const uploadBar = document.getElementById("uploadBar");
const itemCtxMenu = document.getElementById("itemCtxMenu");
const ctxCopy = document.getElementById("ctxCopy");
const ctxFolder = document.getElementById("ctxFolder");
const ctxRemove = document.getElementById("ctxRemove");

let resetTimer = null;
let downPos = null;
let audioCtx = null;
let isMuted = false;
let ctxItem = null;

invoke("is_muted").then((m) => { isMuted = m; });
listen("mute-changed", (e) => { isMuted = !!e.payload; });

function playTone(freq, duration, delay = 0, gainVal = 0.07) {
  if (isMuted) return;
  try {
    if (!audioCtx) audioCtx = new (window.AudioContext || window.webkitAudioContext)();
    const now = audioCtx.currentTime + delay;
    const osc = audioCtx.createOscillator();
    const gain = audioCtx.createGain();
    osc.type = "sine";
    osc.frequency.setValueAtTime(freq, now);
    gain.gain.setValueAtTime(0.0001, now);
    gain.gain.exponentialRampToValueAtTime(gainVal, now + 0.015);
    gain.gain.exponentialRampToValueAtTime(0.0001, now + duration);
    osc.connect(gain);
    gain.connect(audioCtx.destination);
    osc.start(now);
    osc.stop(now + duration + 0.02);
  } catch {}
}

function playConnectSound() {
  playTone(523.25, 0.14, 0, 0.07);
  playTone(659.25, 0.22, 0.08, 0.07);
}

function playDropSound() {
  playTone(698.46, 0.12, 0, 0.08);
  playTone(1046.5, 0.18, 0.06, 0.08);
}

function triggerSuccess() {
  orb.classList.remove("drag-over");
  orb.classList.remove("success");
  orb.classList.add("transferring");

  if (resetTimer) clearTimeout(resetTimer);
  setTimeout(() => {
    orb.classList.remove("transferring");
    void orb.offsetWidth;
    orb.classList.add("success");

    resetTimer = setTimeout(() => {
      orb.classList.remove("success");
    }, 1600);
  }, 260);
}

function nextFrame() {
  return new Promise((resolve) => requestAnimationFrame(() => resolve()));
}

function setStageAnchor(anchor) {
  stage.classList.remove(
    "anchor-top-left",
    "anchor-top-right",
    "anchor-bottom-left",
    "anchor-bottom-right"
  );
  if (
    anchor === "top-left" ||
    anchor === "top-right" ||
    anchor === "bottom-left" ||
    anchor === "bottom-right"
  ) {
    stage.classList.add(`anchor-${anchor}`);
  }
}

function hideAllViews() {
  orbWrapper.style.display = "none";
  orb.style.display = "none";
  menu.classList.remove("open");
  menu.style.display = "none";
  recentPanel.classList.remove("open");
  recentPanel.style.display = "none";
  itemCtxMenu.classList.remove("open");
}

async function showOrb() {
  // 1-frame sync: hide panel first so WebView2 never repaints it in the shrunk rect
  stage.classList.add("is-syncing");
  await nextFrame();
  await invoke("set_window_size", { width: 84, height: 84 });
  setStageAnchor("center");
  hideAllViews();
  orbWrapper.style.display = "flex";
  orb.style.display = "flex";
  await nextFrame();
  stage.classList.remove("is-syncing");
}

async function showMenu() {
  stage.classList.add("is-syncing");
  await nextFrame();
  const anchor = await invoke("set_window_size", { width: 204, height: 210 });
  setStageAnchor(anchor);
  hideAllViews();
  menu.style.display = "flex";
  menu.classList.add("open");
  await nextFrame();
  stage.classList.remove("is-syncing");
}

async function showQr() {
  const info = await invoke("get_server_info");
  stage.classList.add("is-syncing");
  await nextFrame();
  const anchor = await invoke("set_window_size", { width: 340, height: 456 });
  setStageAnchor(anchor);
  hideAllViews();
  qrBox.innerHTML = info.qr_svg;
  recentBody.style.display = "none";
  qrBody.style.display = "flex";
  segIndicator.style.transform = "translateX(70px)";
  recentPanel.style.display = "flex";
  recentPanel.classList.add("open");
  await nextFrame();
  stage.classList.remove("is-syncing");
}

function formatTime(ts) {
  const d = new Date(ts * 1000);
  return d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
}

function getTypeBadge(item) {
  if (item.kind === "text") {
    return { bg: "rgba(10, 132, 255, 0.2)", color: "#0A84FF", svg: '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M4 7h16M4 12h12M4 17h8"/></svg>' };
  }
  const ext = (item.filename.split(".").pop() || "").toLowerCase();
  if (ext === "pdf") {
    return { bg: "rgba(255, 69, 58, 0.2)", color: "#FF453A", svg: '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><path d="M14 2v6h6"/></svg>' };
  }
  if (["zip", "rar", "7z", "tar", "gz"].includes(ext)) {
    return { bg: "rgba(255, 159, 10, 0.2)", color: "#FF9F0A", svg: '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><rect x="3" y="4" width="18" height="16" rx="2"/><path d="M12 4v16"/></svg>' };
  }
  if (["mp4", "mov", "mkv", "avi", "mp3", "wav", "m4a"].includes(ext)) {
    return { bg: "rgba(191, 90, 242, 0.2)", color: "#BF5AF2", svg: '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><polygon points="5 3 19 12 5 21 5 3"/></svg>' };
  }
  return { bg: "rgba(255, 255, 255, 0.12)", color: "#FFFFFF", svg: '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><path d="M14 2v6h6"/></svg>' };
}

async function showRecent() {
  const items = await invoke("get_received_items");
  stage.classList.add("is-syncing");
  await nextFrame();
  const anchor = await invoke("set_window_size", { width: 340, height: 410 });
  setStageAnchor(anchor);
  hideAllViews();
  qrBody.style.display = "none";
  recentBody.style.display = "flex";
  segIndicator.style.transform = "translateX(0px)";
  recentList.innerHTML = "";
  if (!items.length) {
    recentList.innerHTML = '<div class="recent-empty">No items received from phone yet.</div>';
  } else {
    for (const item of items) {
      const card = document.createElement("div");
      card.className = "recent-item";

      card.addEventListener("contextmenu", (e) => {
        e.preventDefault();
        e.stopPropagation();
        ctxItem = item;
        ctxFolder.style.display = item.kind === "file" ? "block" : "none";
        itemCtxMenu.style.left = Math.min(e.clientX, 130) + "px";
        itemCtxMenu.style.top = Math.min(e.clientY, 240) + "px";
        itemCtxMenu.classList.add("open");
      });

      const row = document.createElement("div");
      row.className = "recent-row";

      const badgeInfo = getTypeBadge(item);
      const iconEl = document.createElement("div");
      iconEl.className = "type-badge";
      iconEl.style.background = badgeInfo.bg;
      iconEl.style.color = badgeInfo.color;
      iconEl.innerHTML = badgeInfo.svg;
      row.appendChild(iconEl);

      if (item.kind === "file") {
        const ext = (item.filename.split(".").pop() || "").toLowerCase();
        if (["png", "jpg", "jpeg", "webp", "gif"].includes(ext)) {
          invoke("get_received_thumbnail", { filename: item.filename }).then((dataUrl) => {
            if (dataUrl) {
              const img = document.createElement("img");
              img.className = "thumb-img";
              img.src = dataUrl;
              iconEl.replaceWith(img);
            }
          });
        }
      }

      const name = document.createElement("div");
      name.className = "recent-name";
      const time = document.createElement("div");
      time.className = "recent-time";
      time.textContent = formatTime(item.timestamp);

      const actions = document.createElement("div");
      actions.className = "recent-actions";

      if (item.kind === "file") {
        name.textContent = item.filename;
        const openable = isOpenableFile(item.filename);

        if (openable) {
          const btnOpen = document.createElement("button");
          btnOpen.className = "mini-btn";
          btnOpen.textContent = "Open";
          btnOpen.onclick = () => invoke("open_received_file", { id: item.id });
          actions.appendChild(btnOpen);
        }

        const btnFolder = document.createElement("button");
        btnFolder.className = "mini-btn";
        btnFolder.textContent = openable ? "Folder" : "Show in folder";
        btnFolder.onclick = () => invoke("reveal_received_file", { id: item.id });
        actions.appendChild(btnFolder);
      } else {
        name.textContent = item.content;
        const btnCopy = document.createElement("button");
        btnCopy.className = "mini-btn";
        btnCopy.textContent = "Copy";
        btnCopy.onclick = async () => {
          await invoke("copy_text_to_clipboard", { text: item.content });
          btnCopy.textContent = "Copied!";
          setTimeout(() => { btnCopy.textContent = "Copy"; }, 1000);
        };
        actions.appendChild(btnCopy);

        if (/^https?:\/\//i.test(item.content.trim())) {
          const btnLink = document.createElement("button");
          btnLink.className = "mini-btn";
          btnLink.textContent = "Open Link";
          btnLink.onclick = () => invoke("open_url", { url: item.content.trim() });
          actions.appendChild(btnLink);
        }
      }

      row.appendChild(name);
      row.appendChild(time);
      card.appendChild(row);
      card.appendChild(actions);
      recentList.appendChild(card);
    }
  }

  recentPanel.style.display = "flex";
  recentPanel.classList.add("open");
  await nextFrame();
  stage.classList.remove("is-syncing");
}

// Click (without dragging) opens Recent Drops popover; drag triggers soft edge-snap
orb.addEventListener("pointerdown", (e) => {
  if (e.button === 0) downPos = { x: e.clientX, y: e.clientY };
});

orb.addEventListener("pointerup", (e) => {
  if (e.button === 0 && downPos) {
    const dx = Math.abs(e.clientX - downPos.x);
    const dy = Math.abs(e.clientY - downPos.y);
    downPos = null;
    if (dx < 5 && dy < 5) {
      showRecent();
    } else {
      invoke("snap_to_edge");
    }
  }
});

// Right-click on orb opens quick actions menu
orb.addEventListener("contextmenu", (e) => {
  e.preventDefault();
  showMenu();
});

// Double-click on orb opens QR code
orb.addEventListener("dblclick", (e) => {
  e.preventDefault();
  showQr();
});

// Dismiss menu on Escape or clicking outside
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape") showOrb();
});

document.getElementById("btnClipboard").addEventListener("click", async () => {
  await showOrb();
  await invoke("send_clipboard_text");
});

document.getElementById("btnQr").addEventListener("click", () => {
  showQr();
});

document.getElementById("btnReceived").addEventListener("click", async () => {
  await invoke("open_received_folder");
  await showOrb();
});

document.getElementById("btnClear").addEventListener("click", async () => {
  await invoke("clear_all_drops");
  await showOrb();
});

document.getElementById("btnQuit").addEventListener("click", () => {
  invoke("quit_app");
});

document.getElementById("btnRecentClose").addEventListener("click", () => {
  showOrb();
});

tabRecent.addEventListener("click", () => {
  showRecent();
});

tabQr.addEventListener("click", () => {
  showQr();
});

document.getElementById("btnRecentFolder").addEventListener("click", async () => {
  await invoke("open_received_folder");
  await showOrb();
});

document.getElementById("btnRegenToken").addEventListener("click", async () => {
  const info = await invoke("regenerate_token");
  qrBox.innerHTML = info.qr_svg;
});

document.addEventListener("click", () => {
  itemCtxMenu.classList.remove("open");
});

ctxCopy.addEventListener("click", async () => {
  if (!ctxItem) return;
  if (ctxItem.kind === "file") {
    await invoke("copy_received_file_path", { id: ctxItem.id });
  } else {
    await invoke("copy_text_to_clipboard", { text: ctxItem.content });
  }
  itemCtxMenu.classList.remove("open");
});

ctxFolder.addEventListener("click", async () => {
  if (ctxItem && ctxItem.kind === "file") {
    await invoke("reveal_received_file", { id: ctxItem.id });
  }
  itemCtxMenu.classList.remove("open");
});

ctxRemove.addEventListener("click", async () => {
  if (ctxItem) {
    await invoke("remove_received_item", { id: ctxItem.id });
    showRecent();
  }
  itemCtxMenu.classList.remove("open");
});

listen("tray-show-qr", () => {
  showQr();
});

invoke("take_first_run").then((isFirst) => {
  if (isFirst) showQr();
});

window.addEventListener("blur", () => {
  if (recentPanel.classList.contains("open") || menu.classList.contains("open")) {
    showOrb();
  }
});

// HTML5 drag-and-drop for dragged text / URLs
orb.addEventListener("dragenter", (e) => {
  e.preventDefault();
  if (e.dataTransfer) e.dataTransfer.dropEffect = "copy";
  orb.classList.add("drag-over");
});

orb.addEventListener("dragover", (e) => {
  e.preventDefault();
  if (e.dataTransfer) e.dataTransfer.dropEffect = "copy";
  orb.classList.add("drag-over");
});

orb.addEventListener("dragleave", () => {
  orb.classList.remove("drag-over");
});

orb.addEventListener("drop", async (e) => {
  if (!e.dataTransfer) return;
  const text = e.dataTransfer.getData("text/plain") || e.dataTransfer.getData("text/uri-list");
  if (text && text.trim()) {
    e.preventDefault();
    orb.classList.remove("drag-over");
    await invoke("send_text", { text: text.trim() });
  }
});

// Tauri native drag-and-drop visual feedback
listen("tauri://drag-enter", () => {
  orb.classList.add("drag-over");
});

listen("tauri://drag-leave", () => {
  orb.classList.remove("drag-over");
});

listen("tauri://drag-drop", () => {
  orb.classList.remove("drag-over");
});

// Backend events for sent & received drops
listen("drop-sent", () => {
  playDropSound();
  triggerSuccess();
});

listen("drop-received", () => {
  playDropSound();
  triggerSuccess();
});

listen("upload-progress", async (e) => {
  const { percent } = e.payload;
  if (orb.style.display === "none") return;
  if (!orb.classList.contains("uploading")) {
    await invoke("set_window_size", { width: 260, height: 96 });
    orb.classList.add("uploading");
  }
  uploadLabel.textContent = `Uploading · ${percent}%`;
  uploadBar.style.transform = `scaleX(${Math.max(0, Math.min(1, percent / 100))})`;
});

listen("upload-complete", () => {
  if (!orb.classList.contains("uploading")) return;
  uploadBar.style.transform = "scaleX(1)";
  uploadLabel.textContent = "Uploading · 100%";

  setTimeout(() => {
    uploadLabel.style.opacity = "0";
    uploadLabel.style.transform = "scale(0.92)";

    setTimeout(() => {
      orb.classList.remove("uploading");
      orb.classList.add("done");
      uploadBar.style.transform = "scaleX(0)";
      uploadLabel.style.opacity = "";
      uploadLabel.style.transform = "";

      setTimeout(() => {
        orb.classList.remove("done");
        setTimeout(() => {
          invoke("set_window_size", { width: 84, height: 84 });
        }, 480);
      }, 1200);
    }, 160);
  }, 180);
});

listen("phone-connected", () => {
  connDot.classList.add("active");
  if (recentPanel.classList.contains("open") && qrBody.style.display === "flex") {
    playConnectSound();
    setStageAnchor("center");
    hideAllViews();
    orbWrapper.style.display = "flex";
    orb.style.display = "flex";
    orb.classList.add("settling");
    orb.classList.remove("connected");

    // Let the 52x52 circle render visibly first, then smoothly spring-expand to 168x52
    setTimeout(() => {
      orb.classList.add("connected");

      setTimeout(() => {
        // Keep orb opacity: 1 via .settling throughout the entire pill -> orb collapse
        orb.classList.remove("connected");
        // Resize atomically only after the full 0.58s CSS collapse completes
        setTimeout(async () => {
          stage.classList.add("is-syncing");
          await nextFrame();
          await invoke("set_window_size", { width: 84, height: 84 });
          orb.classList.remove("settling");
          await nextFrame();
          stage.classList.remove("is-syncing");
        }, 650);
      }, 2600);
    }, 60);
  }
});
