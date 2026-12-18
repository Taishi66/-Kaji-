---
name: kaji-doc-guide
description: Reference kaji documentation to create, configure, or explain kaji-specific features like recipes, extensions, sessions, and providers. You MUST read the relevant kaji docs before answering. You MUST NOT rely on training data or assumptions for any kaji-specific fields, values, names, syntax, or commands.
---

Use this skill when working with **kaji-specific features**:
- Creating or editing recipes
- Configuring extensions or providers
- Explaining how kaji features work
- Any kaji configuration or setup task

Do NOT use this skill for:
- General coding tasks unrelated to kaji
- Running existing recipes (just run them directly)

kaji has no documentation website. Do not consult the sites of other projects
as if they documented kaji: field names, commands and defaults may differ.

The docs root for this session is `{{KAJI_DOCS_ROOT}}` (configured with
`KAJI_DOCS_ROOT`). It may be a local filesystem path or an HTTP(S) URL. When it
is a local path read files with the shell/file tools; when it is an HTTP(S) URL
fetch them. Everything below refers to this docs root as `<docs-root>`.

When the docs root is `not set`, there is no doc map: the documentation lives in
the kaji repository, in `README.md` and the `docs/` directory, and the source
code is the final reference for fields and commands. If the current working
directory is a kaji checkout, read those files directly and skip the doc-map
lookup in step 1; otherwise tell the user that you could not find the kaji
documentation and that `KAJI_DOCS_ROOT` can point at it.

## Steps (COMPLETE ALL BEFORE RESPONDING)
1. **Read official docs**
   - Read the doc map from `<docs-root>/kaji-docs-map.md`
   - Search the doc map for pages relevant to the user's topic and get the paths for these pages
   - Use the EXACT paths from the doc map. For example:
   - If doc map shows: `docs/guides/sessions/session-management.md`
   - Read: `<docs-root>/docs/guides/sessions/session-management.md`
   - Do NOT modify or guess paths.
   - **ONLY read paths that are explicitly listed in the doc map - do not guess or infer paths**
   - Read multiple docs in parallel and save to temp files
   - Use the temp files for subsequent searches instead of re-reading

2. **Create/modify content**
   - For kaji configuration files:
      - Consult schema/field reference documentation first
      - **Search the docs to extract the complete schema for each element you plan to use**
      - Extract example snippets to understand usage patterns
      - Create your configuration based on reference specs, following example patterns
      - **⚠️ STOP: Before showing the user, verify output content MUST match the schema and reference in the kaji official documentation:**
         - [ ] Field names match exactly as shown in docs
         - [ ] Required fields/properties are present
         - [ ] Value formats match examples (YAML/JSON syntax, data types, etc.)
      - **If ANY verification fails, revise and repeat this step until ALL verifications pass**
      - **DO NOT present unverified output to the user**

3. **MANDATORY VERIFICATION - CHECK ALL THESE ITEMS BEFORE STEP 4**
   Before writing your final answer:
   - [ ] You MUST NOT rely on training data or assumptions for any kaji-specific fields, values, names, syntax, or commands.
   - [ ] **Did you include "How to Use", CLI commands, or usage instructions?**
      - If YES and user didn't ask for it → **REMOVE IT NOW**
      - If YES and user asked for it → verify exact commands from the docs before including
   - [ ] List all kaji-specific items in your answer (commands, fields, syntax, values, how to use, explanations, etc.)
   - [ ] For each item, verify it is correct according to the docs. If not found, either read the relevant docs NOW and verify, or remove it (if user asked for it, state "I could not find documentation for [X]").

4. **Provide your answer and include a "Verification Completed" section**
   - For EACH kaji-specific item in your response, cite the specific doc file where you verified it

5. **List documentation links**
   - Only include docs actually used
   - When the docs root is an HTTP(S) URL, link to the pages under it
   - Otherwise list the paths relative to the docs root or the repository root (for example `docs/telemetry.md`). Never expose absolute local filesystem paths.
