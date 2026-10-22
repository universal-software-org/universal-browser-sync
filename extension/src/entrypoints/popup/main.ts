const status = document.querySelector<HTMLParagraphElement>('#status')!;

browser.runtime
  .sendMessage('ubs:ping')
  .then((reply: unknown) => (status.textContent = `Background: ${String(reply)}`))
  .catch((err: unknown) => (status.textContent = `Background unavailable: ${String(err)}`));
