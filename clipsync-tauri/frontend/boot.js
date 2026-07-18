// Tag the platform on <html> before first paint. The window is created transparent
// (macOS needs it for vibrancy); on Windows there is no smooth-resizing blur, so
// html.win paints an opaque background — the transparent window then renders solid
// (no black border) and resizes smoothly.
// NOTE: lives in an external file (not inline) so CSP script-src 'self' works.
try { var _p = (navigator.userAgentData && navigator.userAgentData.platform) || navigator.platform || navigator.userAgent;
  if (/win/i.test(_p)) document.documentElement.classList.add("win"); } catch (e) {}
