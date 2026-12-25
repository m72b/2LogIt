# Connect Spotify (live) to 2LogIt

This lets 2LogIt record what you listen to on Spotify on any device (phone, speaker, other PCs), not only on this PC. You create a small Spotify "app" of your own once. Nothing is shared with anyone else, and 2LogIt only asks to read your recently played songs.

If you do not have Spotify Premium, use the [Last.fm guide](lastfm-setup.md) instead.

## What you need

- Spotify Premium on the Spotify account that creates the app. Spotify requires this for apps in its developer dashboard (for as long as the account that owns the app has Premium).
- Personal, non-commercial use. A new Spotify app starts in "Development Mode": it works for the owner plus a small number of other people you add yourself (up to 5 users).
- 2LogIt running, with the dashboard open at Settings > Music services.

## Step 1: Create the app on Spotify

1. Open https://developer.spotify.com/dashboard in your browser and log in with your Spotify account.
2. Choose **Create app**.
3. Fill in the form. Spotify shows the name and description to you on its approval page:
   - **App name:** anything, for example `2LogIt`.
   - **App description:** anything, for example `My listening history`.
   - **Redirect URI:** add exactly `http://127.0.0.1:47821/2logit/spotify/callback`, including the port. The Add Spotify form in 2LogIt shows this address with a Copy button.
   - If the form asks which API or SDK you plan to use, tick **Web API**. (The exact wording of this question may differ on the current dashboard.)
4. Accept Spotify's Developer Terms of Service and save.

## Step 2: Copy the Client ID

1. Open your new app and go to its settings (the dashboard shows an overview page with a **Client ID**).
2. Copy the **Client ID**: 32 letters and digits.
3. You do **not** need the Client secret. Never paste it anywhere.

## Step 3: Allow your account (only if needed)

If the Spotify account you listen with is the same one that owns the app, skip this step. Otherwise:

1. In the app's settings, open **User Management**.
2. Add the name and e-mail address of the Spotify account you listen with. The limit is 5 users.

## Step 4: Sign in from 2LogIt

1. In 2LogIt, open Settings > Music services and press **Add Spotify**.
2. Paste the Client ID and press **Add Spotify**.
3. On the new card press **Sign in**. Your browser opens Spotify's approval page. Check that it names your app and press **Agree**.
4. Go back to 2LogIt. The card says "Signed in", and the first sync starts at once.

## What 2LogIt reads

- Only the permission "Access your recently played items".
- Your last 50 played songs, checked every 30 minutes (and when you press **Sync now**). Spotify does not offer more than 50 at a time, so if you play more than 50 songs in 30 minutes the oldest ones are missed.
- Podcasts and audiobooks are not included.
- Only artist, song, album and times are kept. Songs you already played on this PC while 2LogIt was tracking are not counted twice.

## Troubleshooting

- **"403" or "not allowed" after signing in:** the Spotify account is not under **User Management** of your app, or the account that owns the app no longer has Premium.
- **"This redirect URI is not secure" or "Invalid redirect URI":** use `http://127.0.0.1:47821/2logit/spotify/callback`, then save your changes. The port is required for this 2LogIt build. Replace the portless address if you saved it earlier.
- **2LogIt cannot open port 47821:** finish any other Spotify sign-in or wait for it to expire. If another program uses the port, close it and try again.
- **Wrong Client ID:** use **Change Client ID** on the card. This signs the account out, so press **Sign in** again afterwards.
- **"Quota exceeded" or "rate limit":** Spotify limits how much an app in Development Mode may ask. 2LogIt waits and continues by itself; pressing Sync now will not help until it clears.
- **The browser page says the sign-in finished but 2LogIt does not:** you have 5 minutes from pressing Sign in; press it again if it expired.

## Disconnect

1. In 2LogIt press **Remove** on the card. The stored sign-in is deleted from this PC; plays already recorded stay in your history.
2. To withdraw the access on Spotify's side too, open your Spotify account page, go to **Apps** and remove your app. You can also delete the app in the developer dashboard.
