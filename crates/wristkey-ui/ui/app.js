// WristKey Fluent UI - Application Logic

async function invoke(cmd, args = {}) {
    if (window.__TAURI__?.core?.invoke) {
        return await window.__TAURI__.core.invoke(cmd, args);
    }
    if (window.__TAURI__?.invoke) {
        return await window.__TAURI__.invoke(cmd, args);
    }
    console.warn("Tauri invoke API not detected, running in web mode");
    throw new Error("Tauri API not available");
}

// Safe DOM helper: never inject untrusted strings through innerHTML
function setFeedback(el, text, colorVar, bold = false) {
    if (!el) return;
    el.textContent = "";
    const span = document.createElement("span");
    if (colorVar) span.style.color = colorVar;
    if (bold) span.style.fontWeight = "500";
    span.textContent = String(text ?? "");
    el.appendChild(span);
}

// Application State
let currentStep = 1;
let isScanning = true;
let selectedMac = localStorage.getItem("wristkey_selected_mac") || null;
let targetIrkHex = null;
let unlockThreshold = parseInt(localStorage.getItem("wristkey_unlock_thresh")) || -58;
let lockThreshold = parseInt(localStorage.getItem("wristkey_lock_thresh")) || -80;
let scanInterval = null;
let liveUpdateInterval = null;
let latestUpdateInfo = null;
let isSetupCompleted = localStorage.getItem("wristkey_setup_completed") === "true";
let autoLockEnabled = localStorage.getItem("wristkey_auto_lock") !== "false";
let autoUnlockEnabled = localStorage.getItem("wristkey_auto_unlock") !== "false";
let requireWristEnabled = localStorage.getItem("wristkey_require_wrist") !== "false";
let minimizeToTrayEnabled = localStorage.getItem("wristkey_minimize_to_tray") !== "false";
let startMinimizedEnabled = localStorage.getItem("wristkey_start_minimized") === "true";
let skipFullscreenEnabled = localStorage.getItem("wristkey_skip_fullscreen") === "true";

async function syncEngineSettings() {
    try {
        await invoke("update_engine_settings", {
            newSettings: {
                auto_lock_enabled: autoLockEnabled,
                auto_unlock_enabled: autoUnlockEnabled,
                require_on_wrist: requireWristEnabled,
                lock_threshold_dbm: lockThreshold,
                unlock_threshold_dbm: unlockThreshold,
                tracked_mac: selectedMac,
                target_irk_hex: targetIrkHex || null,
                minimize_to_tray: minimizeToTrayEnabled,
                start_minimized: startMinimizedEnabled,
                skip_lock_in_fullscreen: skipFullscreenEnabled
            }
        });
    } catch (_) {}
}

async function loadAppVersion() {
    try {
        const version = await invoke("get_app_version");
        const tag = document.getElementById("app-version-tag");
        if (tag && version) {
            tag.textContent = `v${version} Fluent`;
        }
    } catch (_) {}
}

async function loadEngineSettings() {
    try {
        const s = await invoke("get_engine_settings");
        if (s) {
            autoLockEnabled = s.auto_lock_enabled;
            autoUnlockEnabled = s.auto_unlock_enabled;
            requireWristEnabled = s.require_on_wrist;
            if (typeof s.minimize_to_tray === "boolean") minimizeToTrayEnabled = s.minimize_to_tray;
            if (typeof s.start_minimized === "boolean") startMinimizedEnabled = s.start_minimized;
            if (typeof s.skip_lock_in_fullscreen === "boolean") skipFullscreenEnabled = s.skip_lock_in_fullscreen;
            lockThreshold = s.lock_threshold_dbm;
            unlockThreshold = s.unlock_threshold_dbm;
            if (s.tracked_mac) {
                selectedMac = s.tracked_mac;
                localStorage.setItem("wristkey_selected_mac", selectedMac);
            }
            if (s.target_irk_hex) {
                targetIrkHex = s.target_irk_hex;
            }
            // Clear any legacy plaintext IRK from localStorage
            localStorage.removeItem("wristkey_target_irk");

            const inputIrk = document.getElementById("input-irk");
            if (inputIrk && targetIrkHex) {
                inputIrk.value = targetIrkHex;
            }
            localStorage.setItem("wristkey_auto_lock", autoLockEnabled);
            localStorage.setItem("wristkey_auto_unlock", autoUnlockEnabled);
            localStorage.setItem("wristkey_require_wrist", requireWristEnabled);
            localStorage.setItem("wristkey_minimize_to_tray", minimizeToTrayEnabled);
            localStorage.setItem("wristkey_start_minimized", startMinimizedEnabled);
            localStorage.setItem("wristkey_skip_fullscreen", skipFullscreenEnabled);
            localStorage.setItem("wristkey_lock_thresh", lockThreshold);
            localStorage.setItem("wristkey_unlock_thresh", unlockThreshold);

            const chkAutoLock = document.getElementById("chk-auto-lock");
            const chkAutoUnlock = document.getElementById("chk-auto-unlock");
            const chkRequireWrist = document.getElementById("chk-require-wrist");
            const chkMinimizeToTray = document.getElementById("chk-minimize-to-tray");
            const chkStartMinimized = document.getElementById("chk-start-minimized");
            const chkSkipFullscreen = document.getElementById("chk-skip-fullscreen");
            if (chkAutoLock) chkAutoLock.checked = autoLockEnabled;
            if (chkAutoUnlock) chkAutoUnlock.checked = autoUnlockEnabled;
            if (chkRequireWrist) chkRequireWrist.checked = requireWristEnabled;
            if (chkMinimizeToTray) chkMinimizeToTray.checked = minimizeToTrayEnabled;
            if (chkStartMinimized) chkStartMinimized.checked = startMinimizedEnabled;
            if (chkSkipFullscreen) chkSkipFullscreen.checked = skipFullscreenEnabled;

            const sliderUnlock = document.getElementById("slider-unlock");
            const sliderLock = document.getElementById("slider-lock");
            const valUnlock = document.getElementById("val-unlock-dbm");
            const valLock = document.getElementById("val-lock-dbm");
            if (sliderUnlock) sliderUnlock.value = unlockThreshold;
            if (valUnlock) valUnlock.textContent = `${unlockThreshold} dBm`;
            if (sliderLock) sliderLock.value = lockThreshold;
            if (valLock) valLock.textContent = `${lockThreshold} dBm`;
            updateThresholdMarkers();
        }
    } catch (_) {}
}

document.addEventListener("DOMContentLoaded", () => {
    initNavigation();
    initScannerControls();
    initIrkControls();
    initCalibrationSliders();
    initVaultHandlers();
    initDashboardHandlers();
    initQuickLock();
    loadAppVersion();
    loadEngineSettings();

    // If configuration was previously completed, jump directly to the live Dashboard
    if (isSetupCompleted) {
        goToStep(4);
    }

    // Start live device polling and status updates
    startLiveScannerPolling();
    startLiveUpdates();

    // Pause unnecessary WebView polling while hidden in system tray
    document.addEventListener("visibilitychange", () => {
        if (!document.hidden && isScanning) {
            pollDiscoveredDevicesOnce();
            pollLiveProximityOnce();
        }
    });

    // Check for updates silently in the background via Rust backend
    setTimeout(checkForUpdates, 3000);
});

async function checkForUpdates() {
    try {
        const update = await invoke("check_for_updates");
        if (update && update.download_url) {
            showUpdateBanner(update);
        }
    } catch (_) {}
}

function refreshUpdateBannerLanguage() {
    if (!latestUpdateInfo) return;
    const titleEl = document.getElementById("update-title-text");
    if (titleEl) {
        titleEl.textContent = t("update.title", { version: latestUpdateInfo.latest_version });
    }
}

function showUpdateBanner(update) {
    latestUpdateInfo = update;
    const banner = document.getElementById("update-banner");
    const titleEl = document.getElementById("update-title-text");
    const btnUpdate = document.getElementById("btn-update-now");
    const btnDismiss = document.getElementById("btn-dismiss-update");

    if (!banner || !titleEl) return;

    titleEl.textContent = t("update.title", { version: update.latest_version });
    banner.style.display = "flex";

    btnUpdate.onclick = async () => {
        btnUpdate.disabled = true;
        btnUpdate.textContent = t("update.downloading");
        try {
            await invoke("download_and_install_update", { downloadUrl: update.download_url });
        } catch (err) {
            alert("Error: " + String(err));
            btnUpdate.disabled = false;
            btnUpdate.textContent = t("update.retry");
        }
    };

    btnDismiss.onclick = () => {
        banner.style.display = "none";
    };
}

function formatDeviceDisplayName(dev) {
    if (dev.irk_matched) {
        if (dev.on_wrist) {
            return dev.has_continuity_state === false ? t("dev.irk_connected") : t("dev.irk_on_wrist");
        }
        return t("dev.irk_idle");
    }
    if (dev.is_confirmed_watch) {
        if (dev.on_wrist) return t("dev.watch_on_wrist");
        return dev.explicitly_off_wrist ? t("dev.watch_off_wrist") : t("dev.watch_idle");
    }
    if (dev.name && !dev.name.startsWith("Apple Device")) {
        return dev.name;
    }
    return t("dev.candidate");
}

function formatLiveDeviceName(reading) {
    if (!reading.current_mac) {
        return t("dash.searching_watch");
    }
    if (reading.is_lost) {
        return t("dev.watch_lost");
    }
    if (reading.irk_matched) {
        if (reading.has_continuity_state === false) {
            return t("dev.irk_connected");
        }
        return reading.on_wrist ? t("dev.irk_on_wrist") : t("dev.irk_idle");
    }
    if (reading.is_confirmed_watch) {
        if (reading.on_wrist) return t("dev.watch_on_wrist");
        return reading.explicitly_off_wrist ? t("dev.watch_off_wrist") : t("dev.watch_idle");
    }
    return reading.device_name || t("dev.candidate");
}

// Convert raw dBm into everyday human-readable proximity using current language
function getHumanSignal(rssi) {
    if (rssi >= -52) {
        return {
            distance: t("signal.very_near_dist"),
            quality: t("signal.very_near_qual"),
            colorClass: "proximity-very-near",
            bars: t("signal.very_near_bars")
        };
    } else if (rssi >= -65) {
        return {
            distance: t("signal.near_dist"),
            quality: t("signal.near_qual"),
            colorClass: "proximity-near",
            bars: t("signal.near_bars")
        };
    } else if (rssi >= -76) {
        return {
            distance: t("signal.mid_dist"),
            quality: t("signal.mid_qual"),
            colorClass: "proximity-mid",
            bars: t("signal.mid_bars")
        };
    } else {
        return {
            distance: t("signal.far_dist"),
            quality: t("signal.far_qual"),
            colorClass: "proximity-far",
            bars: t("signal.far_bars")
        };
    }
}

// Step Navigation (Streamlined 4-Step Wizard)
function initNavigation() {
    const navItems = document.querySelectorAll(".nav-item");
    const nextButtons = document.querySelectorAll(".btn-next");
    const prevButtons = document.querySelectorAll(".btn-prev");
    const btnChangeWatch = document.getElementById("btn-cal-change-watch");

    navItems.forEach(btn => {
        btn.addEventListener("click", () => {
            const step = parseInt(btn.dataset.step);
            goToStep(step);
        });
    });

    nextButtons.forEach(btn => {
        btn.addEventListener("click", () => {
            const next = parseInt(btn.dataset.next);
            goToStep(next);
        });
    });

    prevButtons.forEach(btn => {
        btn.addEventListener("click", () => {
            const prev = parseInt(btn.dataset.prev);
            goToStep(prev);
        });
    });

    if (btnChangeWatch) {
        btnChangeWatch.addEventListener("click", () => goToStep(1));
    }
}

function goToStep(step) {
    currentStep = step;
    document.querySelectorAll(".wizard-step").forEach(el => el.classList.remove("active"));
    document.querySelectorAll(".nav-item").forEach(el => el.classList.remove("active"));

    const targetStep = document.getElementById(`step-${step}`);
    const targetNav = document.querySelector(`.nav-item[data-step="${step}"]`);

    if (targetStep) targetStep.classList.add("active");
    if (targetNav) targetNav.classList.add("active");

    if (step === 3 && typeof loadVaultCredentials === "function") {
        loadVaultCredentials();
    }
}

// Step 1: Scanner & Discovery
function initScannerControls() {
    const btnToggle = document.getElementById("btn-toggle-scan");
    const scanStatusText = document.getElementById("scan-status-text");

    btnToggle.addEventListener("click", () => {
        isScanning = !isScanning;
        if (isScanning) {
            btnToggle.textContent = t("step1.scanning");
            btnToggle.classList.replace("btn-secondary", "btn-primary");
            scanStatusText.textContent = t("step1.status_scanning");
            const sweep = document.querySelector(".radar-sweep");
            if (sweep) sweep.style.display = "block";
        } else {
            btnToggle.textContent = t("step1.paused");
            btnToggle.classList.replace("btn-primary", "btn-secondary");
            scanStatusText.textContent = t("step1.status_paused");
            const sweep = document.querySelector(".radar-sweep");
            if (sweep) sweep.style.display = "none";
        }
    });
}

async function pollDiscoveredDevicesOnce() {
    if (!isScanning || document.hidden) return;
    try {
        const devices = await invoke("get_discovered_devices");
        renderDiscoveredDevices(devices);
    } catch (_) {
        // Scanner starting or web fallback
    }
}

function startLiveScannerPolling() {
    if (scanInterval) clearInterval(scanInterval);
    scanInterval = setInterval(pollDiscoveredDevicesOnce, 700);
}

function buildEmptyStateNode() {
    const wrapper = document.createElement("div");
    wrapper.className = "empty-state";

    const title = document.createElement("div");
    title.style.cssText = "font-size: 14px; font-weight: 500; margin-bottom: 6px;";
    title.textContent = t("step1.empty_title");

    const desc = document.createElement("div");
    desc.style.cssText = "font-size: 12px; color: var(--text-secondary); max-width: 440px; margin: 0 auto; line-height: 1.6;";
    desc.textContent = t("step1.empty_desc");

    wrapper.appendChild(title);
    wrapper.appendChild(desc);
    return wrapper;
}

function renderDiscoveredDevices(devices) {
    const list = document.getElementById("device-list");
    if (!list) return;

    if (!devices || devices.length === 0) {
        list.textContent = "";
        list.appendChild(buildEmptyStateNode());
        return;
    }

    // Keep backend priority order (IRK match -> confirmed watch -> on wrist -> RSSI)
    // Auto-select only when an IRK-matched watch appears or when no IRK and no device are selected yet.
    const hasIrkConfigured = Boolean(targetIrkHex && targetIrkHex.trim().length > 0);
    const irkMatch = devices.find(d => d.irk_matched);
    if (irkMatch && selectedMac !== irkMatch.mac) {
        selectedMac = irkMatch.mac;
        localStorage.setItem("wristkey_selected_mac", selectedMac);
        syncEngineSettings();
    } else if (!hasIrkConfigured && !selectedMac) {
        selectedMac = devices[0].mac;
        localStorage.setItem("wristkey_selected_mac", selectedMac);
        syncEngineSettings();
    }

    // Remove any items that are no longer active
    const activeMacs = new Set(devices.map(d => d.mac));
    list.querySelectorAll(".device-item").forEach(el => {
        const mac = el.getAttribute("data-mac");
        if (mac && !activeMacs.has(mac)) {
            el.remove();
        }
    });

    const empty = list.querySelector(".empty-state");
    if (empty) empty.remove();

    let irkNote = list.querySelector(".irk-waiting-note");
    if (hasIrkConfigured && !irkMatch) {
        if (!irkNote) {
            irkNote = document.createElement("div");
            irkNote.className = "irk-waiting-note";
            irkNote.style.cssText = "font-size: 12px; color: var(--text-secondary); padding: 8px 12px; border-radius: 6px; background: rgba(255, 255, 255, 0.04); margin-bottom: 6px;";
            list.prepend(irkNote);
        }
        irkNote.textContent = t("step1.irk_waiting");
    } else if (irkNote) {
        irkNote.remove();
    }

    devices.forEach((dev, idx) => {
        const signal = getHumanSignal(dev.rssi);
        const isClosestWatch = idx === 0;

        let item = Array.from(list.querySelectorAll(".device-item"))
            .find(el => el.getAttribute("data-mac") === dev.mac);
        if (!item) {
            item = document.createElement("div");
            item.setAttribute("data-mac", dev.mac);
            item.addEventListener("click", () => {
                document.querySelectorAll(".device-item").forEach(el => el.classList.remove("selected"));
                item.classList.add("selected");
                selectedMac = dev.mac;
                localStorage.setItem("wristkey_selected_mac", selectedMac);
                syncEngineSettings();
            });
        }

        const isSelected = hasIrkConfigured ? dev.irk_matched : selectedMac === dev.mac;
        item.className = `device-item ${isSelected ? "selected" : ""} ${!hasIrkConfigured && isClosestWatch ? "is-closest" : ""}`;
        item.style.opacity = hasIrkConfigured && !dev.irk_matched ? "0.6" : "";

        let statusDesc = "";
        if (dev.irk_matched && dev.on_wrist && dev.has_continuity_state === false) {
            statusDesc = t("step1.detected_irk_ble");
        } else if (dev.is_confirmed_watch && dev.on_wrist) {
            statusDesc = t("step1.detected_on_wrist");
        } else if (dev.is_confirmed_watch) {
            statusDesc = `${t("step1.status_idle_off_wrist")} (${dev.action_label || dev.frame_type})`;
        } else {
            statusDesc = `${t("step1.status_candidate")} (${dev.action_label || dev.frame_type})`;
        }

        const deviceIcon = dev.irk_matched || dev.is_confirmed_watch ? "⌚" : "📱";

        // Build item DOM safely using textContent only (prevents BLE LocalName XSS)
        item.textContent = "";

        const leftCol = document.createElement("div");
        const headerRow = document.createElement("div");
        headerRow.style.cssText = "display: flex; align-items: center; gap: 6px; margin-bottom: 4px; flex-wrap: wrap;";

        const nameBadge = document.createElement("span");
        nameBadge.className = "badge-watch";
        nameBadge.textContent = `${deviceIcon} ${formatDeviceDisplayName(dev)}`;
        headerRow.appendChild(nameBadge);

        if (dev.irk_matched) {
            const irkBadge = document.createElement("span");
            irkBadge.className = "badge-closest";
            irkBadge.style.background = "var(--success)";
            irkBadge.style.color = "#000";
            irkBadge.textContent = t("step1.badge_irk_verified");
            headerRow.appendChild(irkBadge);
        } else if (!hasIrkConfigured && isClosestWatch && dev.is_confirmed_watch && dev.on_wrist) {
            const closestBadge = document.createElement("span");
            closestBadge.className = "badge-closest";
            closestBadge.textContent = t("step1.badge_your_watch");
            headerRow.appendChild(closestBadge);
        }

        const subRow = document.createElement("div");
        subRow.style.cssText = "font-size: 11.5px; color: var(--text-secondary); font-family: monospace;";
        subRow.textContent = `${dev.mac} · ${statusDesc}`;

        leftCol.appendChild(headerRow);
        leftCol.appendChild(subRow);

        const rightCol = document.createElement("div");
        rightCol.style.textAlign = "right";

        const proxTag = document.createElement("div");
        proxTag.className = `proximity-tag ${signal.colorClass}`;
        const proxSpan = document.createElement("span");
        proxSpan.textContent = signal.distance;
        proxTag.appendChild(proxSpan);

        const rssiPill = document.createElement("span");
        rssiPill.className = "signal-dbm-pill";
        rssiPill.textContent = `${signal.quality} · ${dev.rssi} dBm`;

        rightCol.appendChild(proxTag);
        rightCol.appendChild(rssiPill);

        item.appendChild(leftCol);
        item.appendChild(rightCol);
        list.appendChild(item);
    });
}

function initIrkControls() {
    const inputIrk = document.getElementById("input-irk");
    const btnSaveIrk = document.getElementById("btn-save-irk");
    const btnClearIrk = document.getElementById("btn-clear-irk");
    const btnReadRegistry = document.getElementById("btn-read-registry-irks");
    const feedback = document.getElementById("irk-feedback");
    const regList = document.getElementById("registry-irk-list");

    if (inputIrk && targetIrkHex) {
        inputIrk.value = targetIrkHex;
    }

    if (btnSaveIrk && inputIrk) {
        btnSaveIrk.addEventListener("click", async () => {
            const raw = inputIrk.value.trim();
            try {
                await invoke("verify_irk", { irk: raw });
                targetIrkHex = raw;
                localStorage.removeItem("wristkey_target_irk");
                await syncEngineSettings();
                setFeedback(feedback, t("step1.irk_saved"), "var(--success)");
            } catch (err) {
                setFeedback(feedback, t("step1.irk_invalid", { err: String(err) }), "var(--danger)");
            }
        });
    }

    if (btnClearIrk) {
        btnClearIrk.addEventListener("click", async () => {
            targetIrkHex = null;
            localStorage.removeItem("wristkey_target_irk");
            if (inputIrk) inputIrk.value = "";
            await syncEngineSettings();
            setFeedback(feedback, t("step1.irk_cleared"), "var(--text-secondary)");
        });
    }

    if (btnReadRegistry) {
        btnReadRegistry.addEventListener("click", async () => {
            if (regList) regList.textContent = "";
            try {
                const keys = await invoke("query_registry_keys");
                const irkKeys = Array.isArray(keys) ? keys.filter(k => k.irk_hex) : [];
                if (irkKeys.length === 0) {
                    setFeedback(feedback, t("step1.irk_none_found"), "var(--text-secondary)");
                    return;
                }
                setFeedback(feedback, t("step1.irk_found_count", { count: irkKeys.length }), "var(--success)");
                if (regList) {
                    irkKeys.forEach(k => {
                        const chip = document.createElement("button");
                        chip.type = "button";
                        chip.className = "btn btn-secondary btn-sm";
                        chip.style.width = "auto";
                        chip.style.fontSize = "11.5px";
                        chip.textContent = `${k.device_mac} (${k.irk_hex.slice(0, 8)}...)`;
                        chip.addEventListener("click", () => {
                            if (inputIrk) {
                                inputIrk.value = k.irk_hex;
                                inputIrk.focus();
                            }
                        });
                        regList.appendChild(chip);
                    });
                }
            } catch (err) {
                const isAdmin = await invoke("is_running_as_admin").catch(() => false);
                const errText = String(err || "");
                const isAccessDenied = errText.toLowerCase().includes("access denied");
                if (feedback) {
                    if (!isAdmin) {
                        setFeedback(feedback, t("step1.irk_admin_needed") + " ", "var(--warning)");
                        const btnAdmin = document.createElement("button");
                        btnAdmin.type = "button";
                        btnAdmin.className = "btn btn-secondary btn-sm";
                        btnAdmin.style.width = "auto";
                        btnAdmin.style.marginLeft = "6px";
                        btnAdmin.textContent = t("step1.btn_relaunch_admin");
                        btnAdmin.addEventListener("click", () => {
                            invoke("relaunch_as_admin").catch(() => {});
                        });
                        feedback.appendChild(btnAdmin);
                    } else if (isAccessDenied) {
                        setFeedback(feedback, t("step1.irk_system_needed"), "var(--warning)");
                    } else {
                        setFeedback(feedback, errText, "var(--danger)");
                    }
                }
            }
        });
    }
}

// Step 2: Distance Calibration Sliders & Thresholds
function initCalibrationSliders() {
    const sliderUnlock = document.getElementById("slider-unlock");
    const sliderLock = document.getElementById("slider-lock");
    const valUnlock = document.getElementById("val-unlock-dbm");
    const valLock = document.getElementById("val-lock-dbm");

    if (sliderUnlock) {
        sliderUnlock.value = unlockThreshold;
        if (valUnlock) valUnlock.textContent = `${unlockThreshold} dBm`;
        sliderUnlock.addEventListener("input", (e) => {
            unlockThreshold = parseInt(e.target.value);
            if (unlockThreshold < lockThreshold + 3) {
                lockThreshold = Math.max(-88, unlockThreshold - 3);
                unlockThreshold = Math.max(unlockThreshold, lockThreshold + 3);
                e.target.value = unlockThreshold;
                if (sliderLock) sliderLock.value = lockThreshold;
                if (valLock) valLock.textContent = `${lockThreshold} dBm`;
                localStorage.setItem("wristkey_lock_thresh", lockThreshold);
            }
            localStorage.setItem("wristkey_unlock_thresh", unlockThreshold);
            if (valUnlock) valUnlock.textContent = `${unlockThreshold} dBm`;
            updateThresholdMarkers();
        });
        sliderUnlock.addEventListener("change", () => {
            syncEngineSettings();
        });
    }

    if (sliderLock) {
        sliderLock.value = lockThreshold;
        if (valLock) valLock.textContent = `${lockThreshold} dBm`;
        sliderLock.addEventListener("input", (e) => {
            lockThreshold = parseInt(e.target.value);
            if (lockThreshold > unlockThreshold - 3) {
                unlockThreshold = Math.min(-45, lockThreshold + 3);
                lockThreshold = Math.min(lockThreshold, unlockThreshold - 3);
                e.target.value = lockThreshold;
                if (sliderUnlock) sliderUnlock.value = unlockThreshold;
                if (valUnlock) valUnlock.textContent = `${unlockThreshold} dBm`;
                localStorage.setItem("wristkey_unlock_thresh", unlockThreshold);
            }
            localStorage.setItem("wristkey_lock_thresh", lockThreshold);
            if (valLock) valLock.textContent = `${lockThreshold} dBm`;
            updateThresholdMarkers();
        });
        sliderLock.addEventListener("change", () => {
            syncEngineSettings();
        });
    }

    updateThresholdMarkers();
}

function updateThresholdMarkers() {
    const minRssi = -88;
    const maxRssi = -42;
    const unlockPct = Math.min(100, Math.max(0, ((unlockThreshold - minRssi) / (maxRssi - minRssi)) * 100));
    const lockPct = Math.min(100, Math.max(0, ((lockThreshold - minRssi) / (maxRssi - minRssi)) * 100));

    const markerUnlock = document.getElementById("marker-unlock");
    const markerLock = document.getElementById("marker-lock");

    if (markerUnlock) {
        markerUnlock.style.left = `${unlockPct}%`;
        const lbl = markerUnlock.querySelector(".marker-label");
        if (lbl) lbl.textContent = t("step2.marker_unlock", { dbm: unlockThreshold });
    }
    if (markerLock) {
        markerLock.style.left = `${lockPct}%`;
        const lbl = markerLock.querySelector(".marker-label");
        if (lbl) lbl.textContent = t("step2.marker_lock", { dbm: lockThreshold });
    }

    const lblLockZone = document.getElementById("dash-lbl-lock-zone");
    const lblUnlockZone = document.getElementById("dash-lbl-unlock-zone");
    if (lblLockZone) lblLockZone.textContent = t("dash.lock_zone", { dbm: lockThreshold });
    if (lblUnlockZone) lblUnlockZone.textContent = t("dash.unlock_zone", { dbm: unlockThreshold });
}

// Step 3: Vault Handlers (DPAPI Credential Storage & Persistence)
let vaultCredentialsLoaded = false;

async function loadVaultCredentials() {
    const domainInput = document.getElementById("vault-domain");
    const usernameInput = document.getElementById("vault-username");
    const passwordInput = document.getElementById("vault-password");
    const vaultFeedback = document.getElementById("vault-feedback");

    // 1. Check metadata of existing saved credentials without exposing plaintext password to WebView
    try {
        const status = await invoke("test_vault");
        if (status && status.username) {
            if (domainInput) domainInput.value = status.domain || ".";
            if (usernameInput) usernameInput.value = status.username;
            if (passwordInput) {
                passwordInput.value = "";
                passwordInput.placeholder = t("step3.ph_pass_saved", { len: status.password_len || 0 });
            }
            if (vaultFeedback && !vaultFeedback.textContent) {
                setFeedback(vaultFeedback, t("step3.succ_loaded"), "var(--success)");
            }
            vaultCredentialsLoaded = true;
        }
    } catch (_) {}

    // 2. Query system user information (local account + linked Microsoft Account if present)
    try {
        const info = await invoke("get_system_user");
        const chipsContainer = document.getElementById("vault-account-chips");

        if (chipsContainer) {
            chipsContainer.textContent = "";

            if (info && info.username) {
                const localChip = document.createElement("button");
                localChip.type = "button";
                localChip.className = "btn btn-secondary btn-sm";
                localChip.style.fontSize = "11.5px";
                localChip.style.padding = "4px 10px";
                localChip.style.borderRadius = "14px";
                localChip.textContent = `💻 ${t("step3.chip_local", { user: info.username })}`;
                localChip.addEventListener("click", () => {
                    if (domainInput) domainInput.value = ".";
                    if (usernameInput) usernameInput.value = info.username;
                });
                chipsContainer.appendChild(localChip);
            }

            if (info && info.msa_email) {
                const msaChip = document.createElement("button");
                msaChip.type = "button";
                msaChip.className = "btn btn-secondary btn-sm";
                msaChip.style.fontSize = "11.5px";
                msaChip.style.padding = "4px 10px";
                msaChip.style.borderRadius = "14px";
                msaChip.textContent = `☁️ ${t("step3.chip_msa", { email: info.msa_email })}`;
                msaChip.addEventListener("click", () => {
                    if (domainInput) domainInput.value = "MicrosoftAccount";
                    if (usernameInput) usernameInput.value = info.msa_email;
                });
                chipsContainer.appendChild(msaChip);
            }
        }

        // If no credentials were saved in vault yet, prefill with detected account
        if (!vaultCredentialsLoaded && info) {
            if (info.msa_email) {
                if (domainInput && !domainInput.value) domainInput.value = "MicrosoftAccount";
                if (usernameInput && !usernameInput.value) usernameInput.value = info.msa_email;
            } else {
                if (domainInput && !domainInput.value) domainInput.value = ".";
                if (usernameInput && !usernameInput.value) usernameInput.value = info.username;
            }
        }
    } catch (_) {}
}

function initVaultHandlers() {
    const btnSaveVault = document.getElementById("btn-save-vault");
    const btnTestVault = document.getElementById("btn-test-vault");
    const btnTestLogon = document.getElementById("btn-test-logon");
    const btnClearVault = document.getElementById("btn-clear-vault");
    const vaultFeedback = document.getElementById("vault-feedback");

    loadVaultCredentials();

    if (btnSaveVault) {
        btnSaveVault.addEventListener("click", async () => {
            const domain = document.getElementById("vault-domain").value.trim() || ".";
            const username = document.getElementById("vault-username").value.trim();
            const passwordInput = document.getElementById("vault-password");
            const password = passwordInput.value;

            if (!username || !password) {
                setFeedback(vaultFeedback, t("step3.err_missing"), "var(--danger)");
                return;
            }

            try {
                await invoke("save_credentials", { domain, username, password });
                passwordInput.value = "";
                passwordInput.placeholder = t("step3.ph_pass_saved", { len: password.length });
                localStorage.setItem("wristkey_setup_completed", "true");
                isSetupCompleted = true;
                vaultCredentialsLoaded = true;
                setFeedback(vaultFeedback, t("step3.succ_saved"), "var(--success)");
            } catch (err) {
                setFeedback(vaultFeedback, String(err), "var(--danger)");
            }
        });
    }

    if (btnTestVault) {
        btnTestVault.addEventListener("click", async () => {
            try {
                const res = await invoke("test_vault");
                localStorage.setItem("wristkey_setup_completed", "true");
                isSetupCompleted = true;
                setFeedback(
                    vaultFeedback,
                    t("step3.succ_test", { user: res.username, domain: res.domain }),
                    "var(--success)"
                );
            } catch (err) {
                setFeedback(vaultFeedback, t("step3.err_test", { err: String(err) }), "var(--danger)");
            }
        });
    }

    if (btnClearVault) {
        btnClearVault.addEventListener("click", async () => {
            try {
                await invoke("clear_credentials");
                const passwordInput = document.getElementById("vault-password");
                if (passwordInput) {
                    passwordInput.value = "";
                    passwordInput.placeholder = t("step3.ph_pass");
                }
                vaultCredentialsLoaded = false;
                setFeedback(vaultFeedback, t("step3.succ_cleared"), "var(--text-secondary)");
            } catch (err) {
                setFeedback(vaultFeedback, String(err), "var(--danger)");
            }
        });
    }

    if (btnTestLogon) {
        btnTestLogon.addEventListener("click", async () => {
            const domainInput = document.getElementById("vault-domain");
            const usernameInput = document.getElementById("vault-username");
            const domain = domainInput.value.trim() || ".";
            const username = usernameInput.value.trim();
            const password = document.getElementById("vault-password").value;

            if (!username || !password) {
                setFeedback(vaultFeedback, t("step3.err_missing"), "var(--danger)");
                return;
            }

            setFeedback(vaultFeedback, t("step3.testing_logon"), "var(--text-secondary)");
            try {
                const res = await invoke("test_windows_logon", { domain, user: username, pass: password });
                if (res.success) {
                    setFeedback(vaultFeedback, `✓ ${res.message}`, "var(--success)", true);
                    if (res.suggested_domain && domainInput) domainInput.value = res.suggested_domain;
                    if (res.suggested_username && usernameInput) usernameInput.value = res.suggested_username;
                } else {
                    const localized = res.error_key ? t(res.error_key) : res.message;
                    const errMsg = localized !== res.error_key ? `${localized} (${res.error_code})` : res.message;
                    setFeedback(vaultFeedback, `❌ ${errMsg}`, "var(--danger)");
                }
            } catch (err) {
                setFeedback(vaultFeedback, `❌ ${String(err)}`, "var(--danger)");
            }
        });
    }

    const btnFinish = document.querySelector('.btn-next[data-next="4"]');
    if (btnFinish) {
        btnFinish.addEventListener("click", () => {
            localStorage.setItem("wristkey_setup_completed", "true");
            isSetupCompleted = true;
        });
    }
}

// Step 4: Dashboard Controls & Persistent Settings
function initDashboardHandlers() {
    const chkAutoLock = document.getElementById("chk-auto-lock");
    const chkAutoUnlock = document.getElementById("chk-auto-unlock");
    const chkRequireWrist = document.getElementById("chk-require-wrist");
    const chkAutostart = document.getElementById("chk-autostart");
    const chkMinimizeToTray = document.getElementById("chk-minimize-to-tray");
    const chkStartMinimized = document.getElementById("chk-start-minimized");
    const chkSkipFullscreen = document.getElementById("chk-skip-fullscreen");

    const btnPause15 = document.getElementById("btn-pause-15");
    const btnPause60 = document.getElementById("btn-pause-60");
    const btnResumeProtect = document.getElementById("btn-resume-protect");

    const btnLockNow = document.getElementById("btn-dash-lock-now");
    const btnCalibrate = document.getElementById("btn-dash-calibrate");
    const btnRescan = document.getElementById("btn-dash-rescan");
    const btnReconfig = document.getElementById("btn-reconfig");

    if (chkAutoLock) {
        chkAutoLock.checked = autoLockEnabled;
        chkAutoLock.addEventListener("change", (e) => {
            autoLockEnabled = e.target.checked;
            localStorage.setItem("wristkey_auto_lock", autoLockEnabled);
            syncEngineSettings();
        });
    }

    if (chkAutoUnlock) {
        chkAutoUnlock.checked = autoUnlockEnabled;
        chkAutoUnlock.addEventListener("change", (e) => {
            autoUnlockEnabled = e.target.checked;
            localStorage.setItem("wristkey_auto_unlock", autoUnlockEnabled);
            syncEngineSettings();
        });
    }

    if (chkRequireWrist) {
        chkRequireWrist.checked = requireWristEnabled;
        chkRequireWrist.addEventListener("change", (e) => {
            requireWristEnabled = e.target.checked;
            localStorage.setItem("wristkey_require_wrist", requireWristEnabled);
            syncEngineSettings();
        });
    }

    if (chkMinimizeToTray) {
        chkMinimizeToTray.checked = minimizeToTrayEnabled;
        chkMinimizeToTray.addEventListener("change", (e) => {
            minimizeToTrayEnabled = e.target.checked;
            localStorage.setItem("wristkey_minimize_to_tray", minimizeToTrayEnabled);
            syncEngineSettings();
        });
    }

    if (chkStartMinimized) {
        chkStartMinimized.checked = startMinimizedEnabled;
        chkStartMinimized.addEventListener("change", (e) => {
            startMinimizedEnabled = e.target.checked;
            localStorage.setItem("wristkey_start_minimized", startMinimizedEnabled);
            syncEngineSettings();
        });
    }

    if (chkSkipFullscreen) {
        chkSkipFullscreen.checked = skipFullscreenEnabled;
        chkSkipFullscreen.addEventListener("change", (e) => {
            skipFullscreenEnabled = e.target.checked;
            localStorage.setItem("wristkey_skip_fullscreen", skipFullscreenEnabled);
            syncEngineSettings();
        });
    }

    if (btnPause15) {
        btnPause15.addEventListener("click", async () => {
            const st = await invoke("set_protection_pause", { minutes: 15 }).catch(() => null);
            if (st) renderProtectionStatus(st);
        });
    }

    if (btnPause60) {
        btnPause60.addEventListener("click", async () => {
            const st = await invoke("set_protection_pause", { minutes: 60 }).catch(() => null);
            if (st) renderProtectionStatus(st);
        });
    }

    if (btnResumeProtect) {
        btnResumeProtect.addEventListener("click", async () => {
            const st = await invoke("resume_protection").catch(() => null);
            if (st) renderProtectionStatus(st);
        });
    }

    if (chkAutostart) {
        invoke("get_autostart_enabled")
            .then((enabled) => { chkAutostart.checked = enabled; })
            .catch(() => {});

        chkAutostart.addEventListener("change", async (e) => {
            try {
                await invoke("set_autostart_enabled", { enabled: e.target.checked });
            } catch (err) {
                console.error("Autostart error:", err);
            }
        });
    }

    if (btnLockNow) {
        btnLockNow.addEventListener("click", async () => {
            try {
                await invoke("test_workstation_lock");
            } catch (err) {
                console.error("Lock error:", err);
            }
        });
    }

    if (btnCalibrate) {
        btnCalibrate.addEventListener("click", () => goToStep(2));
    }

    if (btnRescan) {
        btnRescan.addEventListener("click", () => goToStep(1));
    }

    if (btnReconfig) {
        btnReconfig.addEventListener("click", () => goToStep(2));
    }
}

function initQuickLock() {
    const btnLock = document.getElementById("btn-quick-lock");
    if (btnLock) {
        btnLock.addEventListener("click", async () => {
            try {
                await invoke("test_workstation_lock");
            } catch (err) {
                console.error("Lock error:", err);
            }
        });
    }

    const btnOpenLog = document.getElementById("btn-open-log");
    const logModal = document.getElementById("log-modal");
    const logContent = document.getElementById("log-modal-content");
    const btnLogsClose = document.getElementById("btn-logs-close");
    const btnLogsCopy = document.getElementById("btn-logs-copy");
    const btnLogsOpenFile = document.getElementById("btn-logs-open-file");
    let logRefreshInterval = null;

    async function refreshLiveLogs() {
        if (!logContent || !logModal || logModal.style.display === "none" || document.hidden) return;
        try {
            const lines = await invoke("get_recent_logs", { maxLines: 250 });
            const nearBottom = logContent.scrollHeight - logContent.scrollTop - logContent.clientHeight < 48;
            logContent.textContent = Array.isArray(lines) && lines.length > 0
                ? lines.join("\n")
                : t("logs.empty");
            if (nearBottom) {
                logContent.scrollTop = logContent.scrollHeight;
            }
        } catch (_) {}
    }

    function openLogModal() {
        if (!logModal) return;
        logModal.style.display = "flex";
        refreshLiveLogs();
        if (logContent) logContent.scrollTop = logContent.scrollHeight;
        if (logRefreshInterval) clearInterval(logRefreshInterval);
        logRefreshInterval = setInterval(refreshLiveLogs, 1000);
    }

    function closeLogModal() {
        if (!logModal) return;
        logModal.style.display = "none";
        if (logRefreshInterval) {
            clearInterval(logRefreshInterval);
            logRefreshInterval = null;
        }
    }

    if (btnOpenLog) {
        btnOpenLog.addEventListener("click", openLogModal);
    }

    if (btnLogsClose) {
        btnLogsClose.addEventListener("click", closeLogModal);
    }

    if (logModal) {
        logModal.addEventListener("click", (e) => {
            if (e.target === logModal) closeLogModal();
        });
    }

    document.addEventListener("keydown", (e) => {
        if (e.key === "Escape" && logModal && logModal.style.display !== "none") {
            closeLogModal();
        }
    });

    if (btnLogsCopy && logContent) {
        btnLogsCopy.addEventListener("click", async () => {
            try {
                await navigator.clipboard.writeText(logContent.textContent || "");
                btnLogsCopy.textContent = t("logs.copied");
                setTimeout(() => { btnLogsCopy.textContent = t("logs.copy"); }, 1500);
            } catch (_) {}
        });
    }

    if (btnLogsOpenFile) {
        btnLogsOpenFile.addEventListener("click", async () => {
            try {
                await invoke("open_log_file");
            } catch (err) {
                console.error("Open log error:", err);
            }
        });
    }
}

function renderProtectionStatus(st) {
    const btBanner = document.getElementById("bt-status-banner");
    const btDetail = document.getElementById("bt-status-detail");
    if (btBanner && btDetail) {
        if (!st.bluetooth_active && st.bluetooth_error) {
            btDetail.textContent = st.bluetooth_error;
            btBanner.style.display = "flex";
        } else {
            btBanner.style.display = "none";
        }
    }

    const motorStatus = document.getElementById("dash-motor-status");
    const motorDesc = document.getElementById("dash-motor-desc");
    const btnResume = document.getElementById("btn-resume-protect");
    if (motorStatus) {
        if (st.paused) {
            const mins = st.remaining_seconds ? Math.max(1, Math.ceil(st.remaining_seconds / 60)) : null;
            motorStatus.textContent = mins ? t("dash.val_paused_mins", { mins }) : t("dash.val_paused");
            motorStatus.className = "dash-val";
            motorStatus.style.color = "var(--warning)";
            if (motorDesc) motorDesc.textContent = t("dash.desc_paused");
            if (btnResume) btnResume.style.display = "inline-flex";
        } else {
            motorStatus.textContent = t("dash.val_active");
            motorStatus.className = "dash-val green";
            motorStatus.style.color = "";
            if (motorDesc) motorDesc.textContent = t("dash.desc_monitoring");
            if (btnResume) btnResume.style.display = "none";
        }
    }
}

async function pollLiveProximityOnce() {
    if (!isScanning || document.hidden) return;

    try {
        const st = await invoke("get_protection_status");
        if (st) renderProtectionStatus(st);
    } catch (_) {}

    try {
        const reading = await invoke("get_live_proximity", { mac: selectedMac });
        if (reading) {
            // Update Tracked Device Header
            const elTrackedName = document.getElementById("cal-tracked-name");
            const elTrackedMac = document.getElementById("cal-tracked-mac");
            if (elTrackedName) elTrackedName.textContent = formatLiveDeviceName(reading);
            if (elTrackedMac && reading.current_mac) elTrackedMac.textContent = reading.current_mac;

            // Update Calibration Meter
            const elRssi = document.getElementById("cal-rssi-value");
            const elBar = document.getElementById("cal-meter-bar");
            const elDist = document.getElementById("cal-dist-est");
            const elState = document.getElementById("cal-state-tag");

            if (elRssi) elRssi.textContent = reading.rssi.toFixed(1);
            if (elDist) elDist.textContent = `~${reading.distance_meters.toFixed(1)}m`;

            // Dynamic Percentage: maps -88 dBm (0%) to -42 dBm (100%)
            const minRssi = -88;
            const maxRssi = -42;
            const pct = Math.min(100, Math.max(0, ((reading.rssi - minRssi) / (maxRssi - minRssi)) * 100));
            if (elBar) elBar.style.width = `${pct}%`;

            if (elState) {
                if (reading.is_lost || reading.rssi <= lockThreshold) {
                    elState.textContent = t("step2.state_far");
                    elState.className = "tag-far";
                    elState.style.color = "var(--danger)";
                } else if (reading.rssi >= unlockThreshold) {
                    elState.textContent = t("step2.state_near");
                    elState.className = "tag-near";
                    elState.style.color = "var(--success)";
                } else {
                    elState.textContent = t("step2.state_mid");
                    elState.className = "tag-mid";
                    elState.style.color = "var(--warning)";
                }
            }

            // Update Dashboard Live Proximity View
            const dashName = document.getElementById("dash-device-name");
            const dashMac = document.getElementById("dash-mac-pill");
            const dashRssiLive = document.getElementById("dash-rssi-live");
            const dashDistMeters = document.getElementById("dash-dist-meters");
            const dashMeterBar = document.getElementById("dash-meter-bar");
            const dashZonePill = document.getElementById("dash-zone-pill");
            const dashLiveStatus = document.getElementById("dash-live-status-text");
            const dashLockVal = document.getElementById("dash-lock-val");
            const dashUnlockVal = document.getElementById("dash-unlock-val");
            const dashWrist = document.getElementById("dash-wrist-status");

            if (dashName) dashName.textContent = formatLiveDeviceName(reading);
            if (dashMac && reading.current_mac) dashMac.textContent = reading.current_mac;
            if (dashRssiLive) dashRssiLive.textContent = reading.rssi.toFixed(1);
            if (dashDistMeters) dashDistMeters.textContent = `~${reading.distance_meters.toFixed(1)} m`;
            if (dashMeterBar) dashMeterBar.style.width = `${pct}%`;

            if (dashLockVal) dashLockVal.textContent = `${lockThreshold} dBm`;
            if (dashUnlockVal) dashUnlockVal.textContent = `${unlockThreshold} dBm`;

            const humanSig = getHumanSignal(reading.rssi);
            if (dashZonePill) {
                dashZonePill.className = `proximity-tag ${humanSig.colorClass}`;
                dashZonePill.textContent = "";
                const zoneSpan = document.createElement("span");
                zoneSpan.textContent = humanSig.distance;
                dashZonePill.appendChild(zoneSpan);
            }

            if (dashWrist) {
                const dashWristDesc = document.getElementById("dash-wrist-desc");
                if (reading.irk_matched && reading.has_continuity_state === false && !reading.is_lost) {
                    dashWrist.textContent = t("dash.val_wrist_irk_only");
                    dashWrist.className = "dash-val";
                    dashWrist.style.color = "var(--accent)";
                    if (dashWristDesc) dashWristDesc.textContent = t("dash.desc_irk_only");
                } else if (reading.irk_matched && reading.activity_reporting_disabled && !reading.is_lost) {
                    dashWrist.textContent = t("dash.val_wrist_handoff_off");
                    dashWrist.className = "dash-val";
                    dashWrist.style.color = "var(--warning)";
                    if (dashWristDesc) dashWristDesc.textContent = t("dash.desc_handoff_tip");
                } else if (reading.is_confirmed_watch && reading.on_wrist && reading.is_unlocked && !reading.is_lost) {
                    dashWrist.textContent = t("dash.val_wrist_unlocked");
                    dashWrist.className = "dash-val green";
                    dashWrist.style.color = "";
                    if (dashWristDesc) dashWristDesc.textContent = t("dash.desc_optical");
                } else if (reading.is_confirmed_watch && reading.explicitly_off_wrist) {
                    dashWrist.textContent = t("dash.val_wrist_off");
                    dashWrist.className = "dash-val";
                    dashWrist.style.color = "var(--danger)";
                    if (dashWristDesc) dashWristDesc.textContent = t("dash.desc_optical");
                } else if (reading.is_confirmed_watch && !reading.is_lost) {
                    dashWrist.textContent = t("dash.val_wrist_idle");
                    dashWrist.className = "dash-val";
                    dashWrist.style.color = "var(--warning)";
                    if (dashWristDesc) dashWristDesc.textContent = t("dash.desc_optical");
                } else {
                    dashWrist.textContent = t("dash.searching_watch");
                    dashWrist.className = "dash-val";
                    dashWrist.style.color = "";
                    if (dashWristDesc) dashWristDesc.textContent = t("dash.desc_optical");
                }
            }

            if (dashLiveStatus) {
                if (reading.is_lost || reading.rssi <= lockThreshold) {
                    dashLiveStatus.textContent = t("step2.state_far");
                    dashLiveStatus.style.color = "var(--danger)";
                    if (dashMeterBar) dashMeterBar.style.background = "var(--danger)";
                } else if (reading.rssi >= unlockThreshold) {
                    dashLiveStatus.textContent = t("step2.state_near");
                    dashLiveStatus.style.color = "var(--success)";
                    if (dashMeterBar) dashMeterBar.style.background = "";
                } else {
                    dashLiveStatus.textContent = t("step2.state_mid");
                    dashLiveStatus.style.color = "var(--warning)";
                    if (dashMeterBar) dashMeterBar.style.background = "";
                }
            }
        }
    } catch (_) {}
}

// Step 2 & 4: Live Signal Updates
function startLiveUpdates() {
    if (liveUpdateInterval) clearInterval(liveUpdateInterval);
    liveUpdateInterval = setInterval(pollLiveProximityOnce, 400);
}
