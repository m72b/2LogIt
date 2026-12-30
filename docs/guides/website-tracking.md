# Record the sites you use

2LogIt can show how long you spend on each site. A small browser extension tells the app on your PC which site is in front, for example `youtube.com`. Nothing goes to the internet.

**What it records:** the site name, while the browser is in front and you are not idle.
**What it never records:** page addresses, titles, searches, page contents, private windows, and any site on your "never record" list.

## Turn it on

1. Open 2LogIt and go to **Settings → Websites**.
2. Turn on **Record the sites I use**. 2LogIt writes the extension to your PC and lets your browsers talk to it.
3. Add sites you never want recorded, such as your bank, and press **Save list**.

## Firefox

1. In **Settings → Websites**, open **Add to Firefox** and press the button.
2. Firefox opens and asks whether to add the extension. Press **Add**.

The extension is signed by Mozilla and stays installed. Firefox does not update it by itself: if a new version of 2LogIt brings a newer one, press the button again.

Firefox 142 or newer is needed.

**If nothing happens when you press the button:** open the folder `%LOCALAPPDATA%\2LogIt\browser` in File Explorer and drag `2logit-firefox.xpi` into a Firefox window. The file is there once **Record the sites I use** is on.

## Chrome, Edge and Brave

1. In **Settings → Websites**, open **Add to Chrome, Edge or Brave** and press the button for your browser. It opens the extension in the [Chrome Web Store](https://chromewebstore.google.com/detail/2logit-website-tracking/cgbpjfgepggnbalcbbniahmjpkadolma).
2. Press **Add to Chrome** and confirm. Edge may ask you to allow extensions from other stores first.

**Other Chromium browsers, or if the button does not work:** open the [store page](https://chromewebstore.google.com/detail/2logit-website-tracking/cgbpjfgepggnbalcbbniahmjpkadolma) in that browser yourself. Browsers other than Chrome, Edge and Brave are not tested.

The browser updates the extension by itself. 2LogIt 0.10.1 or newer is needed for the version from the store. If you loaded the extension from a folder before, remove that copy in the browser's extension list.

## Check that it works

Switch between two sites for a minute. **Settings → Websites** should list your browser, and **History** with the type **Websites** should show both sites. If the browser is missing, wait a minute and switch tabs once more: the extension looks for the app at most once a minute.

## Turn it off

Turn the switch off in 2LogIt. Recording stops at once and browsers can no longer start the helper. You can then remove the extension in the browser.
