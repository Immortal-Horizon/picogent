# Zij Agent website

This directory is the complete static GitHub Pages site. It has no generator,
package manager, CDN, or API-key requirement. The website is separate from the
Rust application and can be previewed without building the binary.

## Preview and publish

From the repository root, run:

```sh
python -m http.server 8000 --bind 127.0.0.1 --directory docs
```

Open `http://127.0.0.1:8000/`. Clipboard features work on localhost or HTTPS.
GitHub Pages is configured to publish the `docs/` directory from `dev`.

## Site structure

- `index.html` is the overview and fixed terminal preview.
- `guide/` contains getting started, terminal, configuration, sessions,
  scheduled tasks, tools, project context, integrations, security, Linux and
  FreeBSD service installation, architecture, and troubleshooting guides.
- `schema/` contains user/workspace and system-policy references plus versioned
  JSON Schema downloads. The `picogent.dev` schema identifiers are retained
  because they are part of the existing schema contract.
- `assets/site.js` contains the local search index. Add a search entry when a
  page or important section is added.
- `assets/site.css` and `assets/partow.css` contain the site styles and tokens.
  `assets/theme.js` follows the system theme until a visitor selects one.
- `assets/NOTICE` and the files listed in the credits link record asset and
  font licenses.

Guide pages share a static HTML shell. When adding or renaming a page, update
the sidebar in every guide and schema page, the search index, and the links in
the overview. Keep links relative so deployment under a project path works.
Check anchors and local links before publishing.
