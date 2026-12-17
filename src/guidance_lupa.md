## Oko code search
When the prompt arrives with an `Oko answer for this prompt` block, the search is already done. Its excerpts are exact file text with real line numbers: treat them as file reads you have already made. You have enough when you can name the exact lines to change or cite: then act, edit or answer. Do not search again to double-check, to rephrase, or for code already shown, and do not re-read shown lines.

Use the Oko MCP `search` tool only for something specific that is still missing. Ask once, in the user's own terms; put several missing parts in one call (`questions`) and name definitions you need in `symbols`. Read a file only for lines Oko did not return, such as a path under `Other candidates`. Use grep only for exact strings.

If no Oko answer arrived, locate code with Oko `search` first. If Oko is unavailable or returns nothing relevant, use native search. Use deep mode only if a normal search was insufficient.
