# velark-app

![The start screen: your name, start a room, or join with an invite](../../docs/app-start.png)

[`velark-voice`](../velark-voice/README.md) with a window: talk and write with friends, without an account and without a company in between. One of you opens the room, on their own computer.

It is experimental. It has had no security audit, and nobody has used it with a real microphone yet.

## Talk to somebody

1. Start `velark-app` and type a name.
2. One of you presses **Start**, then **Copy invite**, and sends the invite to the others in any chat.
3. The others paste it (the whole message is fine) and press **Join**.

If your friends are not in your home, tick **Friends outside my home can join** before you start. That asks your router to let them in, and closes the way again when you leave. If your router refuses, there is another way: your friends join with the invite, their window shows a short code, they send it to you, and you paste it under **Let a friend in**. For that, both programs ask public servers of Google, Cloudflare and Nextcloud for your address. Only some company and mobile networks allow neither; the window then says so. Whoever has the invite can enter, so send it only to whom you want there.

* **End-to-end encrypted** at the top means that only who has the invite can read and hear you. A room shown to everybody in your network is not: there it says **Encrypted to the host**, whose computer could listen. No program can keep the people in a call from recording it. [More on this](../velark-voice/README.md).
* **Mute** is also Ctrl+M (Cmd+M on a Mac). A green ring shows who is talking.
* **Mute everyone** (Ctrl+D or Cmd+D), often called deafen: you hear nobody and nobody hears you. Pressed again, your microphone is as it was before.
* A short, quiet chime tells you that somebody came or left, or wrote while you look at another window. Only you hear it, and the echo cancelling keeps it out of your microphone; with cleaning switched off and speakers, the others may hear it through your microphone. Switch it off under **Sound**, before you enter.
* **Hold a key to talk** (under **Sound**, before you enter): you are heard only while the key is down, V unless you press **Change key** and pick another, such as Caps Lock or a side button of the mouse. The room says which key, and whether your microphone is on. **Mute** wins over the key.
  * On **Windows** it also works while a game is in front, and the game still gets the key. A letter you type in another program counts too, so pick a key that writes nothing if you type while in a room. A game that runs as administrator hides the key from Velark unless Velark runs as administrator too.
  * On **macOS and Linux** it works only while the Velark window is in front.
  * A letter you write in Velark's own chat box does not count.
* **File** offers a file of up to 1 GiB to everybody in the room, and so does dropping it on the window. Nothing is sent until somebody presses **Save**, and then only to them, end-to-end encrypted. It goes to your Downloads folder, never over another file, and is not opened. Look at the whole name before you open what somebody sent: a file that ends in `.exe` is a program. Files need a room that is end-to-end encrypted, and everybody needs version 0.6.0 or newer. Who comes later does not see earlier offers, and a lost connection ends them. A file that stops coming is given up after a minute.
* The slider under a name sets how loud *you* hear that person, from silent to twice as loud. It is remembered until you close the program.
* A link in the chat opens in your browser, but only one to a website, and it always shows where it leads. While you look elsewhere, the title of the window counts the new messages. A message that nobody got comes back to where you typed it.
* **Join the last room again** brings you back to the last friend's room that let you in, as long as its host opens it again on the same computer and its address has not changed. **Forget it** deletes the invite from your computer.
* **Show it to everybody in this network** lets others at home press **Search** and enter without an invite. The first time, they are asked to compare a code with yours, since anybody in a network can give a room your name.
* **Sound** chooses the microphone and the speakers, before you enter a room. A headset plugged in meanwhile is listed after you close and open the card again. If a device goes away in a call, the sound goes on by itself: with the next usual one of your system, or, if you chose a certain one, once that is back.
* Before you enter, check your sound under **Sound**. **Test my microphone** shows how loud you come in and says in words what it hears. **Hear myself** records 3 seconds and plays them back once, cleaned the same way as in a room, so you hear what your friends would. The microphone is only open while you test: **Stop**, closing the card, entering a room or a minute ends it.
* Whoever opened the room ends it for everybody by leaving.
* If the connection breaks, it dials again by itself.
* The top left says when the connection is weak or bad. Rest the mouse on it to see how long the way takes and how much is lost. Whoever opened the room always sees **Connected**, since the room is on their computer.
* If your microphone gives nothing but silence for the first ten seconds, the chat says so. Often it is muted, or the system keeps programs from using it.
* **Something wrong with the last call?** After a call, **Copy report** on the start screen copies what happened: when the connection got worse, whether the router let friends in, and how much sound was recorded, sent and received. Paste it into a bug report. It holds no names, messages, invites or addresses, and is gone when you close the program.
* The window cuts a chat message at 2000 characters and keeps about the last 100 kB of chat.

## First start

The programs are not signed, so your system warns about them.

* **Windows**: "More info", then "Run anyway". The firewall may ask too: whoever opens a room has to allow it.
* **macOS**: allow it in System Settings, under Privacy & Security. It then asks for the microphone.
* **Linux**: it needs Vulkan or OpenGL, and X11 or Wayland.

It keeps the name, the choice of devices, the invite of the last room you joined, the key of your room and the keys of rooms found nearby in `%APPDATA%\velark` on Windows, `~/Library/Application Support/velark` on macOS and `~/.config/velark` on Linux.

## Build it

```sh
cargo run --release -p velark-app
```

On Linux that needs `libasound2-dev`. The window is made with [egui](https://github.com/emilk/egui).

The tests open windows without a screen, on loopback and without sound: two of them meet in a real room, write to each other and leave.
