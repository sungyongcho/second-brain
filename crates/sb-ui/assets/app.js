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
