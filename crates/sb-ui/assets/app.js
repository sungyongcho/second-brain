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
