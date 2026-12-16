# Glyph server 0.17.10 - 2026-12-16

- When you sign in on a new device, you can continue with the account open on id.glyph.my or choose another account.
- Fixed missing CORS headers that prevented Glyph from showing plugin download counts and automatically installing seasonal themes such as Jolly.
- YouTube audio and video answer 503 instead of 401/403 when the Companion is off or refuses the Worker. Apps read 401/403 as an expired link and asked again for nothing; now they play the song on the device instead.
- Jams end after 15 minutes with only the host, even during playback. With guests, they end after 15 minutes without playback.
