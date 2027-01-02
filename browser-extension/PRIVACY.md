# BioTorrent Browser Extension — Privacy Policy

**Last updated:** January 2, 2027

BioTorrent's browser extension is designed to hand downloads from your browser to the BioTorrent desktop app installed on your own computer. It respects your privacy completely.

## What the extension does NOT do

- **No analytics or telemetry:** The extension does not track how you use it, collect crash reports, or send usage statistics anywhere.
- **No browsing history collection:** It never reads, stores, or uploads the pages you visit.
- **No external servers:** It does not send any links, filenames, IP addresses, or download details to us or any third party.
- **No ads, cookies, or accounts:** You do not need an account to use the extension.

## How it uses permissions

The extension requests only the minimum browser permissions needed to work:

- **`contextMenus`:** Adds the **Download with BioTorrent** option when you right-click an `http://`, `https://`, or `magnet:` link.
- **`nativeMessaging`:** Sends a link directly to the BioTorrent desktop app running on your own computer (using your browser's built-in Native Messaging connection) and checks whether BioTorrent is currently open.
- **`downloads`:** When BioTorrent is already open and you start a normal download, the extension pauses it briefly and asks whether you want to download with **BioTorrent** or your **Browser (Normal)**. If BioTorrent is closed, it does nothing and lets your browser download normally.

## Local data only

Any link you choose to send to BioTorrent travels solely on your own machine between your browser and the local BioTorrent desktop app. Nothing leaves your computer through the extension.

## Contact

If you have questions about this privacy policy or the extension's source code, please visit the project repository:
https://github.com/hazalkoom/biotorrent
