# Glyph server 0.18.7 - 2026-12-21

- Artist biographies now retry missing provider data and choose the best available verified source.
- Artist catalog indexing keeps response times predictable while refreshing cached profiles in the background.
- Provider failures and incomplete Wikipedia results no longer prevent other artist sources from loading.

# Glyph server 0.18.6 - 2026-12-20

- Artist pages load catalog data, artwork and audience counts in parallel. YouTube descriptions can fill missing biographies.
- The new /v1/tracks/artists endpoint returns Deezer artist credits for up to eight tracks at once.
- Mixes and recommendations take listening preferences for different versions of songs into account.
