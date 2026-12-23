# Privacy

[← Back to Oko](../README.md)

- **Local:** file discovery, indexing and the first keyword and symbol search
  run on your machine. Prepared search data is cached outside your repository.
- **Ranking with Lupa (the default):** your question and the code snippets are
  ranked on your machine and are sent nowhere. The only downloads are one-time:
  Lupa itself, from Hugging Face, and its Python packages. See [lupa](lupa.md).
- **Ranking with Jev (`oko ranker jev`):** your question and selected source
  snippets are sent to TypeSafe AI. With setup's prompt hook, a prompt that
  reads as a code question is searched as you send it, so its first paragraph
  is the question. Deep mode (`oko ask --deep`), which needs Jev, can send more
  snippets across several requests.
- **Ranking with Clef, OpenAI or Gemini (`oko ranker clef`, `clef-2`,
  `clef-flash`, `openai` or `gemini`):** the same question and snippets are sent
  to Cloudflare, OpenAI or Google instead, with your own key.
- **No ranking model:** `--no-jev` searches in keyword order without any
  network request.
- **Update check:** once a day Oko asks GitHub for the latest release number,
  and nothing else. `--no-jev` and `OKO_NO_UPDATE_CHECK=1` turn it off.
- **Cost log (Jev only):** each Jev request's time, workspace path, phase and token counts
  are logged locally for `oko stats`, never the question or code.
  `OKO_NO_JEV_LOG=1` turns it off.
- **Your files:** Oko does not edit your source files.

Jev key storage and cache controls are in [configuration](configuration.md).
