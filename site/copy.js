const COPIED_MS = 1600;

for (const button of document.querySelectorAll("button[data-copy]")) {
  const source = document.getElementById(button.dataset.copy);
  const label = button.textContent;
  button.addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(source.textContent);
      button.textContent = button.dataset.copied;
      setTimeout(() => { button.textContent = label; }, COPIED_MS);
    } catch {
      getSelection().selectAllChildren(source);
    }
  });
  button.hidden = false;
}
