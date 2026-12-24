// Open WebUI loads /static/loader.js on every page; it is empty by default. Tested with 0.12.5.
//
// The chat page asks the server to extract text and build embeddings for every uploaded file,
// whatever model is chosen. hsr reads the original file itself, so when only its models are chosen
// the file is just stored. In any doubt the request is left as it is.
(() => {
  // Ids the hsr function may have in Open WebUI: the list of models shows the id in brackets when
  // you point at a name. Workspace models based on it are recognised too.
  const MODELS = ["hsr_files", "hsr"];

  // Display names of all models, from the list the page loads: name -> is it always hsr?
  let names = new Map();

  const learn = async (response) => {
    try {
      const { data } = await response.json();
      const found = new Map();
      for (const { id, name, info } of data) {
        const hsr = MODELS.includes(id) || MODELS.includes(info?.base_model_id);
        found.set(name, hsr && (found.get(name) ?? true));
      }
      names = found;
    } catch {
      // Not the expected list: keep the previous one.
    }
  };

  const onlyHsr = () => {
    if (location.pathname !== "/" && !location.pathname.startsWith("/c/")) return false;
    // The button shows the name of the chosen model, or "name +1" when there are several.
    const buttons = [...document.querySelectorAll("#model-selector-model-button")];
    return buttons.length > 0 && buttons.every((b) => names.get(b.textContent.trim()) === true);
  };

  const original = window.fetch;
  window.fetch = async function (input, init) {
    const url = typeof input === "string" ? new URL(input, location.href) : null;
    const method = init?.method ?? "GET";
    if (method === "POST" && url?.pathname.endsWith("/api/v1/files/") && onlyHsr()) {
      url.searchParams.set("process", "false");
      return original.call(window, url.href, init);
    }
    const response = await original.call(window, input, init);
    if (method === "GET" && url?.pathname.endsWith("/api/models") && response.ok) {
      learn(response.clone());
    }
    return response;
  };
})();
