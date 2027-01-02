# rutty-viewer

`rutty-view` shows pictures and plays video and music in terminals with Kitty graphics. It is made for
[rutty](https://jit.ghostlypi.com/ghostlypi/rutty), which brings it along, and works in others too.

    rutty-view photo.jpg        # printed; stays in the scrollback
    rutty-view -b photo.jpg     # whole window, with zoom
    rutty-view ~/Pictures       # browse a folder
    rutty-view clip.mp4         # Space, arrows, m, 9 0, q
    rutty-view ~/Music/Album    # one after the other, with the same keys
    curl -s ... | rutty-view -

Video, music, and AVIF, HEIC, JPEG XL and PSD, need `ffmpeg` and `ffprobe`. `rutty-view --help` lists the options and
keys; the defaults come from `viewer` in rutty's settings, which `src/settings.rs` reads for both programs.

    cargo build --release
    ./ci.sh          # its checks

## License

[BSD 3-Clause](LICENSE).
