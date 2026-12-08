//! Modular page scanners injected into the embedded webview.
//!
//! Each scanner is its own module and registers a single object with:
//! - `type`: the stable key from [`dafa_core::FileType`];
//! - `collect(scope)`: returns raw URLs found in `scope.document`.
//!
//! The shared contract below resolves every URL against the page base,
//! keeps only HTTP(S) sources, removes duplicates, and posts normalised
//! `{ type, url }` records to the application.

pub mod images;

const CONTRACT: &str = r#"
(function () {
  window.__dafaScanners = window.__dafaScanners || [];
  window.__dafaRegisterScanner = function (scanner) {
    window.__dafaScanners.push(scanner);
  };
  function normalize(scanner) {
    var scope = { document: document, baseUrl: document.baseURI };
    var values = scanner.collect(scope) || [];
    var seen = {};
    var items = [];
    for (var index = 0; index < values.length; index += 1) {
      var value = values[index];
      if (!value) {
        continue;
      }
      var resolved;
      try {
        resolved = new URL(value, scope.baseUrl).href;
      } catch (error) {
        continue;
      }
      if (!/^https?:/i.test(resolved) || seen[resolved]) {
        continue;
      }
      seen[resolved] = true;
      items.push({ type: scanner.type, url: resolved });
    }
    return items;
  }
  window.__dafaScan = function (types) {
    var allowed = null;
    if (Array.isArray(types)) {
      allowed = {};
      for (var index = 0; index < types.length; index += 1) {
        allowed[types[index]] = true;
      }
    }
    var items = [];
    for (var scannerIndex = 0; scannerIndex < window.__dafaScanners.length; scannerIndex += 1) {
      var scanner = window.__dafaScanners[scannerIndex];
      if (allowed && !allowed[scanner.type]) {
        continue;
      }
      items = items.concat(normalize(scanner));
    }
    window.ipc.postMessage(JSON.stringify(items));
  };
  window.addEventListener('load', function () {
    window.__dafaScan(null);
  });
  var scanTimer = null;
  window.addEventListener('scroll', function () {
    if (scanTimer) {
      window.clearTimeout(scanTimer);
    }
    scanTimer = window.setTimeout(function () {
      window.__dafaScan(null);
    }, 250);
  }, { passive: true });
})();
"#;

/// Builds the initialization script: contract first, then each scanner.
pub fn initialization_script() -> String {
    let mut script = String::from(CONTRACT);
    script.push_str(images::SCRIPT);
    script
}
