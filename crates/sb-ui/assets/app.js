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
