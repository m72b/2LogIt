# Connect Last.fm to 2LogIt

Last.fm records ("scrobbles") what you play from Spotify, phone players and many other apps. 2LogIt reads your public scrobbles, so it works without Spotify Premium and for music played on any device.

**You need Last.fm Pro.** Since 1 December 2026, Last.fm only gives API keys to accounts with a paid Pro subscription, and 2LogIt needs such a key. Without Pro, use [Spotify](spotify-setup.md) or let 2LogIt record what plays on your PC.

## Step 1: Get your plays into Last.fm

1. Create an account at https://www.last.fm if you do not have one.
2. Connect your music to it:
   - **Spotify:** on last.fm, open your Settings and look for Applications (the Spotify connection), or in the Spotify app look under Settings for a "Connect to Last.fm" or scrobbling option. The exact menu names change over time; follow the current prompts.
   - **Other players** (phone players, desktop players, speakers, streaming apps): most have a Last.fm or "scrobbling" option in their own settings, or you can use Last.fm's scrobbler apps. Check the player's help.
3. Play something and confirm it appears on your Last.fm profile.
4. In your Last.fm privacy settings, make sure your recent listening is **not** hidden. 2LogIt cannot read a profile that hides it.

## Step 2: Create an API key

2LogIt uses your own Last.fm API key, so nothing is shared with other people.

1. While logged in to Last.fm with an active Pro subscription, open https://www.last.fm/api/account/create.
2. Fill in the form: a contact e-mail, an application name (for example `2LogIt personal`) and a short description (for example `My own listening history`). Leave **Callback URL** and **Application homepage** empty: Last.fm says the callback URL is only used for web sign-in, and 2LogIt doesn't sign in to Last.fm at all. Submitting the form means you agree to the Last.fm API terms of service.
3. Submit. Last.fm shows an **API key** and a **shared secret**. Copy the API key (32 characters). You do **not** need the shared secret.

## Step 3: Add it to 2LogIt

1. Open 2LogIt > Settings > Music services and press **Add Last.fm**.
2. Enter your Last.fm **user name** (the name in your profile address, `last.fm/user/<name>`) and the **API key**, then press **Add Last.fm**.
3. The first sync starts at once.

## What 2LogIt reads

- Your public scrobbles: artist, song, album and time. Nothing else is kept.
- The whole history once, then new scrobbles every 30 minutes. A large history is read gently (about one request per second plus one per distinct song to look up its length), so it can take hours; the card shows the progress and it continues by itself.
- Song lengths are estimates: the length Last.fm knows, or else the gap to your next scrobble (at most 10 minutes). Plays of Last.fm are marked "estimated".
- If the same song also came from Spotify (live or an imported file) or was recorded on this PC, only one copy counts; Spotify wins over Last.fm.
- The song playing right now is shown but only counted once Last.fm has scrobbled it.
- Storage: Last.fm's terms limit how much of its data may be stored. 2LogIt stops importing at about 90 MB of Last.fm data (the limit is 100 MB).
- Last.fm data in 2LogIt is credited "Powered by AudioScrobbler" with a link to https://www.last.fm. Personal, non-commercial use only.

## Troubleshooting

- **"This profile hides its recent listening":** turn off the privacy setting that hides recent listening on Last.fm.
- **"Last.fm does not know this user name":** check the spelling of the name from your profile address.
- **Error 26 (suspended key) or an invalid key:** Last.fm has disabled the key, or it was copied wrongly. Check or create a key on https://www.last.fm/api/accounts, then use **Change API key** on the card.
- **Error 29 (rate limit):** Last.fm asked for a pause. 2LogIt waits and continues by itself.
- **Nothing new appears:** check that the plays show on your Last.fm profile first; 2LogIt checks every 30 minutes, or press **Sync now**.

## Disconnect

Press **Remove** on the card. The stored API key is deleted from this PC and plays already recorded stay in your history. You can also delete the API account on Last.fm.
