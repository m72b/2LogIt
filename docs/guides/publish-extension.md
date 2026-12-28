# Publish the browser extension in the Chrome Web Store

One listing covers Chrome, Edge and Brave. Everything to upload is in `target\chrome-store`.

## Before you start

* A Google account with 2-Step Verification, and a card for the one-time fee (about $5).
* A public web page with the privacy policy. The text is in [extension-privacy.md](extension-privacy.md). Replace `CONTACT-ADDRESS-HERE` with an address you are happy to show publicly. A public GitHub Gist works.
* A public page where people can download 2LogIt. The extension does nothing without the app, and Google's reviewers need it too.

## Part 1: upload a draft and get the ID

1. Open <https://chrome.google.com/webstore/devconsole> and sign in.
2. Accept the agreement and pay the fee.
3. Under **Account**, enter a publisher name and a contact email, and confirm the email.
4. Press **New item** and upload `2logit-chrome-store-1.0.1.zip`.
5. Copy the **item ID**: 32 letters, shown in the dashboard and in the page address.

2LogIt must know this ID, otherwise the store version cannot reach the app. The current ID, `apbemkljapgppeppemcemodennobflna`, is included from 0.7.0 on. Do not submit until that version can be downloaded.

## Part 2: store listing

* **Description:**

  > See how long you spend on each site, in 2LogIt.
  >
  > This extension is a companion to the 2LogIt app for Windows and needs it to work. It tells the app on your PC which site is in front, for example github.com, while your browser is in use.
  >
  > • Only the site name is passed on. Never the full address, page title, searches or page contents.
  > • Incognito windows are never read.
  > • The extension makes no internet connections. Your history stays in a database on your PC.
  > • You can list sites that are never recorded, or turn tracking off, in 2LogIt under Settings > Websites.

* **Category:** Tools. **Language:** English.
* **Store icon:** `icon-128.png`
* **Screenshot:** `screenshot-1280x800.png`
* **Small promo tile:** `promo-440x280.png`

## Part 3: privacy

* **Single purpose:**

  > Tells the 2LogIt app on the same PC the name of the site in front, so the user can see how long they spend on each site.

* **Why `tabs`:**

  > Needed to read the address of the active tab when the user switches tabs or pages. Only the host name is kept; the rest is discarded in the extension.

* **Why `nativeMessaging`:**

  > Needed to pass the host name to the 2LogIt app installed on the same PC. This is the only place the extension sends data.

* **Remote code:** No.
* **Data collected:** tick **Web history** only.
* Tick the three statements about not selling or misusing data.
* **Privacy policy:** the address of your public page.

## Part 4: distribution

* **Payments:** free.
* **Visibility:** **Unlisted**. Only people with the link can find it. You can change this to Public later.
* **Regions:** all.

## Part 5: test instructions and submit

Paste this under **Test instructions**, with your download address:

> This extension needs the 2LogIt app for Windows: DOWNLOAD-ADDRESS-HERE
> 1. Install and open 2LogIt.
> 2. Go to Settings > Websites and turn on "Record the sites I use".
> 3. Install this extension and switch between two sites for a minute.
> 4. Settings > Websites lists the browser, and History (type Websites) shows both sites.
> No account is needed.

Then press **Submit for review**. You get an email when it is decided.

## Updating it later

Raise `version` in the manifest, make a new zip, and upload it under **Package** in the same item. Browsers update installed copies by themselves.
