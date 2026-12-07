// Restores the saved theme as early as the page allows. A separate module,
// because Astro inlines import-free scripts and the chat's CSP forbids
// inline scripts.
try {
  const theme = localStorage.getItem("waddle:theme");
  if (theme === "daylight" || (theme === "system" && matchMedia("(prefers-color-scheme: light)").matches)) {
    document.documentElement.setAttribute("data-theme", "daylight");
  }
} catch {}
