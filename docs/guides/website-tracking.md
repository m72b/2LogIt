# Record the sites you use

2LogIt can show how long you spend on each site. A small browser extension tells the app on your PC which site is in front, for example `youtube.com`. Nothing goes to the internet.

**What it records:** the site name, while the browser is in front and you are not idle.
**What it never records:** page addresses, titles, searches, page contents, private windows, and any site on your "never record" list.

## Turn it on

1. Open 2LogIt and go to **Settings → Websites**.
2. Turn on **Record the sites I use**. 2LogIt writes the extension to your PC and lets your browsers talk to it.
3. Add sites you never want recorded, such as your bank, and press **Save list**.

The page shows the exact file paths for the next steps, each with a **Copy** button.

## Firefox

**To try it.** Open `about:debugging#/runtime/this-firefox`, press **Load Temporary Add-on…** and choose the `manifest.json` shown in 2LogIt. Firefox removes it when it closes.

**To keep it.** Firefox only keeps extensions that Mozilla has signed. You can have your own copy signed without listing it publicly:

1. Sign in at <https://addons.mozilla.org/developers/> with your Mozilla account.
2. Submit a new add-on and choose **On your own**.
3. Upload the `2logit-firefox.zip` shown in 2LogIt.
4. When it is signed, download the file and open it in Firefox.

Firefox 140 or newer is needed.

## Chrome, Edge and Brave

1. Open `chrome://extensions` (Edge and Brave change it to their own address).
2. Turn on **Developer mode**.
3. Press **Load unpacked** and choose the `chrome` folder shown in 2LogIt.

The browser may remind you about developer mode extensions when it starts. That is expected for an extension that does not come from a store.

## Check that it works

Switch between two sites for a minute. **Settings → Websites** should list your browser, and **History** with the type **Websites** should show both sites. If the browser is missing, wait a minute and switch tabs once more: the extension looks for the app at most once a minute.

## Turn it off

Turn the switch off in 2LogIt. Recording stops at once and browsers can no longer start the helper. You can then remove the extension in the browser.
