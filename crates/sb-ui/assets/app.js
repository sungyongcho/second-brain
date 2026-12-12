// Light/dark theme toggle; the choice is kept in localStorage.
(function () {
  var root = document.documentElement;
  var stored = null;
  try { stored = window.localStorage.getItem("sb-theme"); } catch (e) { stored = null; }
  if (stored === "dark" || stored === "light") {
    root.setAttribute("data-theme", stored);
  } else if (window.matchMedia && window.matchMedia("(prefers-color-scheme: dark)").matches) {
    root.setAttribute("data-theme", "dark");
  }
  document.addEventListener("DOMContentLoaded", function () {
    var button = document.getElementById("theme-toggle");
    if (!button) { return; }
    button.addEventListener("click", function () {
      var next = root.getAttribute("data-theme") === "dark" ? "light" : "dark";
      root.setAttribute("data-theme", next);
      try { window.localStorage.setItem("sb-theme", next); } catch (e) { /* ignore */ }
    });
  });
})();

// Zoom the content, keeping the controls within reach even on a narrow display.
(function () {
  var min = 80;
  var max = 200;
  var percent = 100;
  try { percent = Number(window.localStorage.getItem("sb-zoom")); } catch (e) { /* ignore */ }
  if (!(percent >= min && percent <= max && percent % 10 === 0)) { percent = 100; }
  var style = document.documentElement.style;
  style.setProperty("--viewer-zoom", String(percent / 100));
  document.addEventListener("DOMContentLoaded", function () {
    var controls = document.getElementById("viewer-zoom");
    if (!controls || !CSS.supports("zoom", "1")) { return; }
    var smaller = document.getElementById("zoom-out");
    var reset = document.getElementById("zoom-reset");
    var larger = document.getElementById("zoom-in");
    function render() {
      smaller.disabled = percent <= min;
      larger.disabled = percent >= max;
      reset.textContent = percent + "%";
      reset.setAttribute("aria-label", "Zoom " + percent + "%. Reset to 100%.");
    }
    function setZoom(value) {
      percent = Math.max(min, Math.min(max, value));
      style.setProperty("--viewer-zoom", String(percent / 100));
      try { window.localStorage.setItem("sb-zoom", String(percent)); } catch (e) { /* ignore */ }
      render();
    }
    smaller.addEventListener("click", function () { setZoom(percent - 10); });
    reset.addEventListener("click", function () { setZoom(100); });
    larger.addEventListener("click", function () { setZoom(percent + 10); });
    render();
    controls.hidden = false;
  });
})();

document.addEventListener("DOMContentLoaded", function () {
  var toggle = document.getElementById("diff-toggle");
  if (!toggle) { return; }
  var diffs = document.querySelectorAll("pre.diff");
  var mode = document.getElementById("diff-mode");
  function setScroll(scroll) {
    diffs.forEach(function (diff) { diff.classList.toggle("diff-wrap", !scroll); });
    toggle.textContent = scroll ? "Wrap long lines" : "Scroll long lines";
    mode.textContent = scroll ? "Long lines scroll horizontally." : "Long lines wrap.";
  }
  var scroll = false;
  try { scroll = window.sessionStorage.getItem("sb-diff-scroll") === "true"; } catch (e) { /* ignore */ }
  setScroll(scroll);
  toggle.addEventListener("click", function () {
    scroll = !scroll;
    setScroll(scroll);
    try { window.sessionStorage.setItem("sb-diff-scroll", String(scroll)); } catch (e) { /* ignore */ }
  });
  toggle.hidden = false;
});

document.addEventListener("DOMContentLoaded", function () {
  var panel = document.querySelector(".rejection");
  if (!panel) { return; }
  var reason = document.getElementById("reject-reason");
  var confirm = panel.querySelector("button.reject");
  var options = panel.querySelector(".reason-options");
  var choices = options.querySelectorAll("button");
  function update() {
    confirm.disabled = !reason.validity.valid;
    choices.forEach(function (button) {
      button.setAttribute("aria-pressed", String(reason.value === button.textContent));
    });
  }
  choices.forEach(function (button) {
    button.addEventListener("click", function () {
      reason.value = reason.value === button.textContent ? "" : button.textContent;
      update();
    });
  });
  reason.placeholder = "Choose a reason or type your own";
  reason.addEventListener("input", update);
  panel.addEventListener("keydown", function (event) {
    if (event.isComposing) { return; }
    if (event.key === "Escape") { panel.open = false; }
    // Finishing the text is not a decision. Only activate the confirmation button to submit.
    if (event.key === "Enter" && event.target === reason) { event.preventDefault(); }
  });
  panel.addEventListener("toggle", function () {
    if (panel.open) {
      panel.scrollIntoView({ block: "nearest" });
    } else {
      reason.value = "";
      update();
      panel.querySelector("summary").focus();
    }
  });
  update();
  options.hidden = false;
});

document.addEventListener("DOMContentLoaded", function () {
  var notice = document.getElementById("viewer-countdown");
  if (!notice) { return; }
  var end;
  function render() {
    notice.hidden = end === null;
    if (notice.hidden) { return; }
    var seconds = Math.max(0, Math.ceil((end - performance.now()) / 1000));
    var message = seconds === 0 ? "The viewer has closed. You can close this page." :
      "Nothing waits for approval. The viewer closes in " + seconds +
      (seconds === 1 ? " second." : " seconds.");
    if (message !== notice.textContent) { notice.textContent = message; }
  }
  window.updateViewerCountdown = function (millis) {
    end = millis === null ? null : performance.now() + millis;
    render();
  };
  window.updateViewerCountdown(notice.dataset.millis === "" ? null : Number(notice.dataset.millis));
  var pending = false;
  var timer = setInterval(function () {
    render();
    if (pending) { return; }
    var script = document.createElement("script");
    script.src = "/countdown.js";
    script.onload = script.onerror = function (event) {
      pending = false;
      script.remove();
      if (event.type === "error" && end !== null && performance.now() >= end) {
        render();
        clearInterval(timer);
      }
    };
    pending = true;
    document.head.appendChild(script);
  }, 1000);
});

document.addEventListener("DOMContentLoaded", function () {
  var form = document.getElementById("audit-settings-form");
  if (!form) { return; }
  var catalog = {};
  try { catalog = JSON.parse(form.dataset.catalog || "{}"); } catch (e) { catalog = {}; }
  var providers = catalog.providers && typeof catalog.providers === "object" ? catalog.providers : {};
  var providerSelect = document.getElementById("audit-provider");
  var modelSelect = document.getElementById("audit-model");
  var modelToggle = document.getElementById("model-list-toggle");
  var customRow = document.getElementById("audit-custom-model-row");
  var customInput = document.getElementById("audit-custom-model");
  var effortRow = document.getElementById("audit-effort-row");
  var effortSelect = document.getElementById("audit-effort");
  var fastRow = document.getElementById("audit-fast-row");
  var fastLabel = document.getElementById("audit-fast-label");
  var fastSelect = document.getElementById("audit-fast");
  var ultracodeRow = document.getElementById("audit-ultracode-row");
  var ultracodeSelect = document.getElementById("audit-ultracode");
  var help = document.getElementById("audit-options-help");
  if (!providerSelect || !modelSelect || !modelToggle || !customRow || !customInput || !effortRow ||
      !effortSelect || !fastRow || !fastLabel || !fastSelect || !ultracodeRow ||
      !ultracodeSelect || !help) {
    return;
  }
  var allEffortLevels = Array.isArray(catalog.effort_levels) && catalog.effort_levels.length ?
    catalog.effort_levels : ["low", "medium", "high", "xhigh", "max", "ultra"];

  function objectValue(value) {
    return value && typeof value === "object" && !Array.isArray(value) ? value : {};
  }

  function present(value) {
    return value !== undefined && value !== null && value !== "";
  }

  function providerInfo(id) {
    return id && providers[id] ? objectValue(providers[id]) : null;
  }

  function capabilitiesOf(info) {
    return info ? objectValue(info.capabilities) : {};
  }

  function targetFor(provider) {
    return provider === "auto" ? (catalog.auto_target || null) : provider;
  }

  function savedFor(provider) {
    if (provider === "auto") { return objectValue(catalog.auto_saved); }
    var info = providerInfo(provider);
    return info ? objectValue(info.saved) : {};
  }

  function configuredDefaults(provider, target) {
    var global = objectValue(catalog.auto_config_defaults);
    var info = providerInfo(target);
    var specific = info ? objectValue(info.config_default) : {};
    function choose(first, second) {
      return first !== undefined && first !== null ? first : second;
    }
    if (provider === "auto") {
      return {
        model: choose(global.model, specific.model),
        effort: choose(global.effort, specific.effort),
        fast: choose(global.fast, specific.fast),
        ultracode: choose(global.ultracode, specific.ultracode)
      };
    }
    return {
      model: choose(specific.model, global.model),
      effort: choose(specific.effort, global.effort),
      fast: choose(specific.fast, global.fast),
      ultracode: choose(specific.ultracode, global.ultracode)
    };
  }

  function option(value, label) {
    var element = document.createElement("option");
    element.value = value;
    element.textContent = label;
    return element;
  }

  function replaceOptions(select, values) {
    while (select.firstChild) { select.removeChild(select.firstChild); }
    values.forEach(function (item) { select.appendChild(option(item.value, item.label)); });
  }

  function hasOption(select, value) {
    for (var index = 0; index < select.options.length; index += 1) {
      if (select.options[index].value === value) { return true; }
    }
    return false;
  }

  function selectValue(select, value) {
    select.value = hasOption(select, value) ? value : "";
  }

  function booleanValue(value) {
    return value === true ? "true" : value === false ? "false" : "";
  }

  function modelLabel(model) {
    var id = String(model.id || "");
    var label = String(model.label || id);
    if (!id) { return label; }
    if (label.indexOf(id) !== -1) { return label; }
    return label === id ? id : label + " (" + id + ")";
  }

  function modelsOf(info) {
    return info && Array.isArray(info.models) ? info.models : [];
  }

  function providerName(id) {
    var info = providerInfo(id);
    if (!info) { return String(id || "unknown provider"); }
    return String(info.label || id) + " (" + String(id) + ")";
  }

  function selectedModel(info) {
    var selected = modelSelect.value;
    var models = modelsOf(info);
    for (var index = 0; index < models.length; index += 1) {
      if (models[index] && models[index].id === selected) { return objectValue(models[index]); }
    }
    return null;
  }

  function capabilityLevels(caps) {
    return Array.isArray(caps.effort_levels) ? caps.effort_levels : [];
  }

  function effortLevelsFor(target, caps, model) {
    if (model && Array.isArray(model.effort_levels) && model.effort_levels.length) {
      return model.effort_levels;
    }
    if (!target) { return allEffortLevels; }
    return capabilityLevels(caps);
  }

  function unsupportedSuffix() {
    return " (unsupported — select Provider default to clear)";
  }

  function syncHelp() {
    var provider = providerSelect.value;
    var target = targetFor(provider);
    var info = providerInfo(target);
    var caps = capabilitiesOf(info);
    var saved = savedFor(provider);
    var model = selectedModel(info);
    var parts = [];
    if (provider === "auto") {
      parts.push(target ?
        "Automatic selection currently uses " + providerName(target) + "." :
        "Automatic selection has no active provider target.");
    } else {
      parts.push("Options are saved for " + providerName(provider) + ".");
    }
    if (caps.effort_requires_model === true) {
      parts.push("Effort overrides require a model without an effort variant.");
    }
    if (typeof caps.options_note === "string" && caps.options_note) {
      parts.push(caps.options_note.replace(/[.]+$/, "") + ".");
    }
    if (capabilityLevels(caps).length === 0 && present(saved.effort)) {
      parts.push("The saved effort override is unsupported — select Provider default to clear it.");
    }
    if (caps.supports_fast !== true && present(saved.fast)) {
      parts.push("The saved fast mode override is unsupported — select Provider default to clear it.");
    }
    if (model && model.supports_fast === false) {
      parts.push("The selected model does not support fast mode.");
    }
    if (caps.supports_ultracode !== true && present(saved.ultracode)) {
      parts.push("The saved ultracode override is unsupported — select Provider default to clear it.");
    }
    if (info && typeof info.note === "string" && info.note) {
      parts.push("Model refresh note: " + info.note);
    }
    help.textContent = parts.join(" ");
  }

  function triStateValues(enabledLabel, disabledLabel, unsupportedSaved, savedValue) {
    var enabled = enabledLabel;
    var disabled = disabledLabel;
    if (unsupportedSaved && savedValue === true) { enabled += unsupportedSuffix(); }
    if (unsupportedSaved && savedValue === false) { disabled += unsupportedSuffix(); }
    return [
      { value: "", label: "Provider default" },
      { value: "true", label: enabled },
      { value: "false", label: disabled }
    ];
  }

  function syncFast(caps, saved, model, desired) {
    var hasSaved = present(saved.fast);
    var visible = caps.supports_fast === true || hasSaved;
    var modelBlocks = !!(model && model.supports_fast === false);
    if (modelBlocks && !hasSaved) { desired = ""; }
    var enabled = visible && (!modelBlocks || hasSaved);
    var unsupportedSaved = hasSaved && (caps.supports_fast !== true || modelBlocks);
    replaceOptions(fastSelect, triStateValues(
      typeof caps.fast_label === "string" && caps.fast_label ? caps.fast_label : "Enabled",
      "Disabled (standard)",
      unsupportedSaved,
      saved.fast
    ));
    fastRow.hidden = !visible;
    fastSelect.disabled = !enabled;
    selectValue(fastSelect, visible ? desired : "");
  }

  function syncUltracode(caps, saved, desired) {
    var hasSaved = present(saved.ultracode);
    var visible = caps.supports_ultracode === true || hasSaved;
    var unsupportedSaved = hasSaved && caps.supports_ultracode !== true;
    replaceOptions(ultracodeSelect, triStateValues(
      "Enabled (ultracode)",
      "Disabled",
      unsupportedSaved,
      saved.ultracode
    ));
    ultracodeRow.hidden = !visible;
    ultracodeSelect.disabled = !visible;
    selectValue(ultracodeSelect, visible ? desired : "");
  }

  function syncModel(preserveCurrentValues) {
    var provider = providerSelect.value;
    var target = targetFor(provider);
    var info = providerInfo(target);
    var caps = capabilitiesOf(info);
    var saved = savedFor(provider);
    var previousEffort = effortSelect.value;
    var model = selectedModel(info);
    var providerLevels = capabilityLevels(caps);
    var hasSavedEffort = present(saved.effort);
    var supportsEffort = !target || providerLevels.length > 0 || hasSavedEffort;
    var levels = effortLevelsFor(target, caps, model);
    var desiredEffort = preserveCurrentValues && previousEffort ? previousEffort :
      (hasSavedEffort ? String(saved.effort) : "");
    var effortValues = [{ value: "", label: "Provider default" }];
    var seenLevels = new Set();
    levels.forEach(function (level) {
      var value = String(level);
      if (seenLevels.has(value)) { return; }
      seenLevels.add(value);
      effortValues.push({ value: value, label: value });
    });
    if (desiredEffort && !seenLevels.has(desiredEffort)) {
      effortValues.push({
        value: desiredEffort,
        label: desiredEffort + (providerLevels.length === 0 ?
          unsupportedSuffix() : " (saved — unsupported by model)")
      });
    }
    replaceOptions(effortSelect, effortValues);
    effortRow.hidden = !supportsEffort;
    effortSelect.disabled = !supportsEffort;
    selectValue(effortSelect, supportsEffort ? desiredEffort : "");

    var custom = modelSelect.value === "__custom__";
    customRow.hidden = !custom;
    customInput.disabled = !custom;
    customInput.required = custom;
    var desiredFast = preserveCurrentValues ? fastSelect.value : booleanValue(saved.fast);
    syncFast(caps, saved, model, desiredFast);
    syncHelp();
  }

  function modelOptions(current, expanded) {
    var provider = providerSelect.value;
    var target = targetFor(provider);
    var info = providerInfo(target);
    var saved = savedFor(provider);
    var defaults = configuredDefaults(provider, target);
    var modelValues = [{
      value: "",
      label: defaults.model ? "Config default (" + defaults.model + ")" : "Provider default"
    }];
    var models = modelsOf(info);
    var featured = new Set(info && info.featured || []);
    var hidden = 0;
    models.forEach(function (model) {
      var id = model.id;
      if (!featured.has(id) && id !== saved.model && id !== current) {
        hidden += 1;
        if (!expanded) { return; }
      }
      var concise = target === "claude-code" && !expanded && models.every(function (other) {
        return other.id === id || other.label !== model.label;
      });
      modelValues.push({ value: id, label: concise ? model.label : modelLabel(model) });
    });
    if (saved.model && !models.some(function (model) { return model.id === saved.model; })) {
      modelValues.push({ value: String(saved.model), label: String(saved.model) + " (saved)" });
    }
    modelValues.push({ value: "__custom__", label: "Custom model ID…" });
    replaceOptions(modelSelect, modelValues);
    selectValue(modelSelect, current);
    modelToggle.hidden = hidden === 0 && !expanded;
    modelToggle.textContent = expanded ? "Show fewer" : "Show all models";
    modelToggle.href = expanded ? "/audit#audit-settings-form" : "/audit?models=all#audit-settings";
    modelToggle.setAttribute("aria-expanded", String(expanded));
  }

  function syncProvider(preserveCurrentValues) {
    var provider = providerSelect.value;
    var info = providerInfo(targetFor(provider));
    var saved = savedFor(provider);
    modelOptions(preserveCurrentValues ? modelSelect.value : (saved.model || ""),
      preserveCurrentValues && modelToggle.getAttribute("aria-expanded") === "true");
    syncModel(preserveCurrentValues);
    var caps = capabilitiesOf(info);
    syncUltracode(caps, saved, preserveCurrentValues ? ultracodeSelect.value : booleanValue(saved.ultracode));
    syncHelp();
  }

  modelToggle.addEventListener("click", function (event) {
    event.preventDefault();
    modelOptions(modelSelect.value, modelToggle.getAttribute("aria-expanded") !== "true");
  });
  providerSelect.addEventListener("change", function () { syncProvider(false); });
  modelSelect.addEventListener("change", function () { syncModel(true); });
  syncProvider(true);
});

// Keep viewport position across same-page POST -> 303 redirects (e.g. /audit controls),
// anchoring to the submitted card so flash notices or option row changes above do not shift it.
document.addEventListener("DOMContentLoaded", function () {
  var STORAGE_KEY = "sb-scroll-restore";
  // The next page load in this tab consumes the entry; the limit only guards a submit that never navigated.
  var TTL_MS = 300000;

  function samePagePost(form) {
    if (!form || String(form.method || "").toLowerCase() !== "post") { return false; }
    var action = form.getAttribute("action");
    if (!action) { return true; }
    try {
      var target = new URL(action, window.location.href);
      if (target.origin !== window.location.origin) { return false; }
      var here = window.location.pathname;
      return target.pathname === here || target.pathname.indexOf(here + "/") === 0;
    } catch (e) {
      return false;
    }
  }

  document.addEventListener("submit", function (event) {
    var form = event.target;
    if (event.defaultPrevented || !samePagePost(form)) { return; }
    var section = form.closest ? form.closest("section[id]") : null;
    var details = document.querySelector(".provider-details");
    var payload = {
      path: window.location.pathname,
      x: window.scrollX || 0,
      y: window.scrollY || 0,
      anchorId: section ? section.id : null,
      anchorTop: section ? section.getBoundingClientRect().top : null,
      openPanels: Array.from(document.querySelectorAll(".audit-panel[open]"), function (panel) {
        return panel.parentElement.id;
      }),
      detailsOpen: !!(details && details.open),
      ts: Date.now()
    };
    try { window.sessionStorage.setItem(STORAGE_KEY, JSON.stringify(payload)); } catch (e) { /* ignore */ }
  });

  var raw = null;
  try {
    raw = window.sessionStorage.getItem(STORAGE_KEY);
    if (raw !== null) { window.sessionStorage.removeItem(STORAGE_KEY); }
  } catch (e) { raw = null; }
  if (!raw) { return; }

  var saved = null;
  try { saved = JSON.parse(raw); } catch (e) { saved = null; }
  if (!saved || saved.path !== window.location.pathname ||
      typeof saved.ts !== "number" || Date.now() - saved.ts > TTL_MS) {
    return;
  }

  if (Array.isArray(saved.openPanels)) {
    document.querySelectorAll(".audit-panel").forEach(function (panel) {
      panel.open = saved.openPanels.includes(panel.parentElement.id);
    });
  }
  if (saved.detailsOpen) {
    var details = document.querySelector(".provider-details");
    if (details) { details.open = true; }
  }

  function applyScroll() {
    var x = typeof saved.x === "number" ? saved.x : 0;
    var y = typeof saved.y === "number" ? saved.y : 0;
    if (saved.anchorId && typeof saved.anchorTop === "number") {
      var anchor = document.getElementById(saved.anchorId);
      if (anchor) {
        y = Math.max(0, (window.scrollY || 0) + (anchor.getBoundingClientRect().top - saved.anchorTop));
      }
    }
    window.scrollTo(x, Math.round(y));
  }

  function maybeShowToast() {
    var flash = document.getElementById("flash-notice");
    if (!flash || flash.getBoundingClientRect().bottom >= 0) { return; }
    var isError = flash.classList.contains("error");
    var toast = document.createElement("div");
    toast.className = "toast " + (isError ? "toast-error" : "toast-ok");
    toast.setAttribute("role", isError ? "alert" : "status");
    var text = document.createElement("span");
    text.textContent = flash.textContent || "";
    var close = document.createElement("button");
    close.type = "button";
    close.className = "toast-close";
    close.setAttribute("aria-label", "Dismiss notice");
    close.textContent = "×";
    close.addEventListener("click", function () { toast.remove(); });
    toast.appendChild(text);
    toast.appendChild(close);
    document.body.appendChild(toast);
    if (!isError) {
      window.setTimeout(function () { if (toast.parentNode) { toast.remove(); } }, 4500);
    }
  }

  applyScroll();
  if (typeof window.requestAnimationFrame === "function") {
    window.requestAnimationFrame(function () {
      applyScroll();
      maybeShowToast();
    });
  } else {
    maybeShowToast();
  }
});

// Status dashboard: a tooltip for marks that carry data-v/data-l, and the UTC times shown in
// the reader's time zone (day headers and the strip's hour ticks follow the local day).
document.addEventListener("DOMContentLoaded", function () {
  var root = document.querySelector(".sb");
  if (!root) { return; }
  var MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
  function pad(n) { return (n < 10 ? "0" : "") + n; }
  function hm(d) { return pad(d.getHours()) + ":" + pad(d.getMinutes()); }
  function dayOf(d) { return d.getDate() + " " + MONTHS[d.getMonth()]; }

  var tip = document.createElement("div");
  tip.className = "sb-tip";
  tip.setAttribute("role", "tooltip");
  tip.hidden = true;
  var value = document.createElement("strong");
  var label = document.createElement("span");
  tip.appendChild(value);
  tip.appendChild(label);
  root.appendChild(tip);
  function place(x, y) {
    var r = tip.getBoundingClientRect();
    var left = Math.min(window.innerWidth - r.width - 8, Math.max(8, x + 12));
    var top = y - r.height - 12;
    if (top < 8) { top = y + 18; }
    tip.style.left = left + "px";
    tip.style.top = top + "px";
  }
  root.addEventListener("pointerover", function (ev) {
    var el = ev.target.closest("[data-v]");
    if (!el) { return; }
    value.textContent = el.getAttribute("data-v");
    label.textContent = el.getAttribute("data-l") || "";
    tip.hidden = false;
    place(ev.clientX, ev.clientY);
  });
  root.addEventListener("pointermove", function (ev) {
    if (!tip.hidden && ev.target.closest("[data-v]")) { place(ev.clientX, ev.clientY); }
  });
  root.addEventListener("pointerout", function (ev) {
    var el = ev.target.closest("[data-v]");
    if (el && !(ev.relatedTarget && el.contains(ev.relatedTarget))) { tip.hidden = true; }
  });

  root.querySelectorAll("time[datetime][data-fmt]").forEach(function (el) {
    var d = new Date(el.getAttribute("datetime"));
    if (isNaN(d.getTime())) { return; }
    var fmt = el.getAttribute("data-fmt");
    el.textContent = fmt === "hm" ? hm(d) : fmt === "d" ? dayOf(d) : dayOf(d) + " " + hm(d);
    el.title = el.getAttribute("datetime");
  });
  var zone = "";
  try { zone = Intl.DateTimeFormat().resolvedOptions().timeZone || ""; } catch (e) { zone = ""; }
  var zoneLabel = /^(Etc\/)?(UTC|GMT)$/.test(zone) ? "UTC" :
    zone ? zone.split("/").pop().replace(/_/g, " ") + " time" : "local time";
  root.querySelectorAll("[data-tz]").forEach(function (el) { el.textContent = zoneLabel; });

  var lastDay = null;
  root.querySelectorAll(".jr").forEach(function (list) {
    Array.prototype.slice.call(list.querySelectorAll("li.day")).forEach(function (h) { list.removeChild(h); });
    Array.prototype.slice.call(list.querySelectorAll("li.je")).forEach(function (li) {
      var t = li.querySelector("time[datetime]");
      if (!t) { return; }
      var key = dayOf(new Date(t.getAttribute("datetime")));
      if (key !== lastDay) {
        var h = document.createElement("li");
        h.className = "day";
        h.textContent = key;
        list.insertBefore(h, li);
        lastDay = key;
      }
    });
  });

  var NS = "http://www.w3.org/2000/svg";
  root.querySelectorAll("svg.strip[data-t0]").forEach(function (svg) {
    var t0 = Number(svg.getAttribute("data-t0")) * 1000;
    var t1 = Number(svg.getAttribute("data-t1")) * 1000;
    var ticks = svg.querySelector("g.ticks");
    if (!ticks || !(t1 > t0)) { return; }
    while (ticks.firstChild) { ticks.removeChild(ticks.firstChild); }
    var bottom = String((Number(svg.getAttribute("height")) || 34) - 2);
    var d = new Date(t0);
    d.setMinutes(0, 0, 0);
    d.setHours(d.getHours() - (d.getHours() % 4) + 4);
    for (; d.getTime() <= t1; d.setHours(d.getHours() + 4)) {
      var x = ((d.getTime() - t0) / (t1 - t0) * 100).toFixed(2) + "%";
      var line = document.createElementNS(NS, "line");
      line.setAttribute("class", "grid");
      line.setAttribute("x1", x);
      line.setAttribute("x2", x);
      line.setAttribute("y1", "0");
      line.setAttribute("y2", "20");
      ticks.appendChild(line);
      var text = document.createElementNS(NS, "text");
      text.setAttribute("x", x);
      text.setAttribute("y", bottom);
      text.setAttribute("text-anchor", "middle");
      text.textContent = d.getHours() === 0 ? "00:00 · " + dayOf(d) : hm(d);
      ticks.appendChild(text);
    }
    svg.querySelectorAll(".m[data-t]").forEach(function (mark) {
      var at = new Date(Number(mark.getAttribute("data-t")) * 1000);
      mark.setAttribute("data-v", hm(at) + " · " + mark.getAttribute("data-k"));
    });
  });
});
