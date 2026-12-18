// loaded by the dashboard page after start: adds a marker the page test looks for
(function () {
  var b = document.createElement("div");
  b.id = "sample-addon-mark";
  b.hidden = true;
  b.textContent = "sample add-on loaded";
  document.body.append(b);
  window.__sampleAddon = true;
})();
