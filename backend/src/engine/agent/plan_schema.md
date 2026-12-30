## Plan schema

Your final response MUST end with a ```json fenced block containing a single JSON object with this shape:

```json
{
  "steps": [
    {
      "id": "<unique step id>",
      "depends_on": ["<other step id>"],   // optional; defaults to previous step
      "parallel": false,                      // run operations[] in parallel
      "operations": [
        // EITHER a static call:
        {"tool": "<tool>", "args": {<literal arg map>}},
        // OR an LLM-generated call:
        {"tool": "<tool>", "generate": {
          "instructions": "<what the LLM should produce>",
          "output_schema": "<JSON shape that becomes the tool's args>",
          "max_tokens": 4096                  // optional
        }}
      ]
    }
  ],
  "validation": [                              // optional
    {"tool": "<validator tool>", "args": {...},
     "success_condition": "$.passed === true"} // optional; $ = tool output
  ],
  "on_success": [{"tool": "<tool>", "args": {...}}],   // optional
  "on_failure": [{"tool": "<tool>", "args": {...}}]    // optional
}
```

Rules:
- Every ``operations[].tool`` and ``validation[].tool`` MUST be from the Available tools list above. Other names fail plan validation and route to fallback.
- Use ``args`` when arg values are literals you decide now. Use ``generate`` when an LLM should produce them at run time (e.g., the body of a write_file).
- ``parallel: true`` runs that step's operations concurrently (FORK_JOIN). Cross-step concurrency is via ``depends_on`` — a step starts when all listed deps complete.
- ``validation`` runs after all steps; ``on_success`` runs if every validation passes, ``on_failure`` otherwise. With no ``validation``, ``on_success`` always runs. ``steps`` may be empty for a pure gate (validation + on_success).
- ``success_condition`` is a restricted expression, not full JavaScript: ``$``, ``$.a.b`` or ``$['k']`` field access; string, number, true, false, null literals; ``=== !== == != < <= > >=``; ``&& || !``; parentheses. No function calls, no ``??`` or ``?.``, no member access on a parenthesized expression.
- The JSON must parse cleanly. Match brackets and escape strings.
