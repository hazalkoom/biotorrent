# WebView test dependencies and notices

The [DOM harness](harness.mjs) uses `jsdom` to run the embedded UI against synthetic snapshots without launching a desktop window. The [private test manifest](package.json) pins it as the only direct development dependency. The [lockfile](package-lock.json) records all 29 packages, including 28 transitive dependencies. The desktop binary and its embedded assets do not include this test installation.

## Locked packages

The license column gives each package’s declaration. Look under `tests/ui/node_modules/<package>/` for the listed files after installation. All packages except `saxes` include a separate license file. Refresh this inventory and check bundled notices whenever the lockfile changes.

| Package | Version | Declared license | Notice file | Copyright or note |
| --- | --- | --- | --- | --- |
| `@exodus/bytes` | 1.16.0 | MIT | `LICENSE` | 2024–2025 Exodus Movement |
| `bcp-47` | 3.0.1 | MIT | `license` | Titus Wormer |
| `bcp-47-match` | 3.0.0 | MIT | `license` | Titus Wormer |
| `character-entities` | 2.0.2 | MIT | `license` | 2015 Titus Wormer |
| `data-urls` | 8.0.0 | MIT | `LICENSE.txt` | Domenic Denicola |
| `decimal.js` | 10.6.0 | MIT | `LICENCE.md` | 2025 Michael Mclaughlin |
| `entities` | 9.0.0 | BSD-2-Clause | `LICENSE` | Felix Böhm |
| `html-encoding-sniffer` | 7.0.0 | MIT | `LICENSE.txt` | Domenic Denicola |
| `is-alphabetical` | 2.0.1 | MIT | `license` | 2016 Titus Wormer |
| `is-alphanumerical` | 2.0.1 | MIT | `license` | 2016 Titus Wormer |
| `is-decimal` | 2.0.1 | MIT | `license` | 2016 Titus Wormer |
| `is-potential-custom-element-name` | 1.0.1 | MIT | `LICENSE-MIT.txt` | Mathias Bynens |
| `jsdom` | 31.3.0 | MIT | `LICENSE.txt` | 2010 Elijah Insua and the additional credits below |
| `lru-cache` | 11.6.8 | BlueOak-1.0.0 | `LICENSE.md` | Blue Oak Model License 1.0.0 |
| `parse5` | 8.1.1 | MIT | `LICENSE` | 2013–2019 Ivan Nikulin |
| `parse5-parser-stream` | 8.1.1 | MIT | `LICENSE` | 2013–2019 Ivan Nikulin |
| `punycode` | 2.3.1 | MIT | `LICENSE-MIT.txt` | Mathias Bynens |
| `saxes` | 6.0.0 | ISC | `package.json` | License field only. No standalone license file in this package. |
| `tldts` | 7.6.10 | MIT | `LICENSE` | 2017 Thomas Parisot, 2018 Rémi Berson |
| `tldts-core` | 7.6.10 | MIT | `LICENSE` | 2017 Thomas Parisot, 2018 Rémi Berson |
| `tough-cookie` | 6.1.1 | BSD-3-Clause | `LICENSE` | 2015 Salesforce.com, Inc. |
| `tr46` | 7.0.0 | MIT | `LICENSE.md` | Sebastian Mayr |
| `undici` | 8.14.1 | MIT | `LICENSE` | Matteo Collina and Undici contributors. See additional notices below. |
| `w3c-xmlserializer` | 6.0.0 | MIT | `LICENSE.md` | Sebastian Mayr |
| `webidl-conversions` | 8.0.1 | BSD-2-Clause | `LICENSE.md` | 2014 Domenic Denicola |
| `whatwg-mimetype` | 5.0.0 | MIT | `LICENSE.txt` | Domenic Denicola |
| `whatwg-url` | 17.3.2 | MIT | `LICENSE.txt` | Sebastian Mayr |
| `xml-name-validator` | 5.0.0 | Apache-2.0 | `LICENSE.txt` | Apache License 2.0 |
| `xmlchars` | 2.2.0 | MIT | `LICENSE` | Louis-Dominique Dubeau and contributors to xmlchars |

## Additional bundled notices

- `jsdom/LICENSE.txt` credits MIT-licensed material from cdoublev/css (Guillaume Lebas), CSSTree (2016–2026 Roman Dvornov), webref (2020 World Wide Web Consortium) and node-unicode (Mathias Bynens). The same file includes the W3C Software and Document License (2023) for modified CSS Color 4 conversion code (2026 World Wide Web Consortium) and the Unicode License v3 for Unicode Character Database 18.0.0 (1991–2026 Unicode, Inc.).
- `undici/lib/milo/LICENSE.md` covers Milo under ISC and credits Paolo Insogna, NearForm and other contributors from 2023 onward.
- `undici/lib/web/fetch/LICENSE` covers fetch code under MIT and credits Ethan Arrowood (2020).
