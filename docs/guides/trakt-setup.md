# Connect Trakt to 2LogIt

1. In the [Trakt developer portal](https://developer.trakt.tv/docs/create-an-app), create a personal **Development** app. Trakt requires a verified GitHub account for developer registration. Add the redirect URI `http://127.0.0.1:47822/2logit/trakt/callback`.
2. In 2LogIt, open **Settings → Media connections → Trakt**. Paste the app's **Client ID**, select **Sign in to Trakt**, and approve access in your browser. The desktop app uses PKCE and only needs the Client ID.
3. Back in 2LogIt, select **Sync now**. Open **Media** and select **Trakt** under **Source** to see the imported watches.

Each sync reads up to 2,500 recent watch-history entries. Durations use the runtime Trakt reports for the movie or episode. Entries without a usable runtime are skipped. 2LogIt counts a matching watch once when a directly tracked session overlaps at least half of the shorter session. Repeat watches at different times remain separate.

To check duplicate counting, pick a movie or episode already recorded by 2LogIt and present in Trakt around the same time. Sync Trakt twice. In **Media**, set **Source** to **All**, open the title's row, and check that the watch appears once.

**Disconnect Trakt** clears the saved sign-in on this PC and keeps imported watches. To revoke provider access, remove the app's authorization in Trakt. Your app uses Trakt but is not endorsed or certified by Trakt.
