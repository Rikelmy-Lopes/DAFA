//! Image scanner: reports `<img>` and `<source>` sources.

/// Registered with the shared scanner contract in `scanners::CONTRACT`.
pub const SCRIPT: &str = r#"
(function () {
  function add(values, value) {
    if (value) {
      values.push(value);
    }
  }
  function addSrcset(values, value) {
    if (!value) {
      return;
    }
    value.split(',').forEach(function (part) {
      add(values, part.trim().split(/\s+/)[0]);
    });
  }
  window.__dafaRegisterScanner({
    type: 'images',
    collect: function (scope) {
      var document = scope.document;
      var values = [];
      var images = document.images || [];
      for (var index = 0; index < images.length; index += 1) {
        var image = images[index];
        add(values, image.currentSrc);
        add(values, image.src);
        add(values, image.getAttribute('data-src'));
        add(values, image.getAttribute('data-original'));
        add(values, image.getAttribute('data-lazy-src'));
        addSrcset(values, image.getAttribute('srcset'));
      }
      var sources = document.querySelectorAll('source[src], source[srcset]');
      for (var sourceIndex = 0; sourceIndex < sources.length; sourceIndex += 1) {
        add(values, sources[sourceIndex].getAttribute('src'));
        addSrcset(values, sources[sourceIndex].getAttribute('srcset'));
      }
      return values;
    }
  });
})();
"#;
