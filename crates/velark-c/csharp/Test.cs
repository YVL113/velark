// Both ends in one loop that never waits. Ends with 0 if everything came back.
using System;
using System.Diagnostics;
using System.Linq;
using System.Threading;
using Velark;

static class Test
{
    static Config Settings(Keys keys)
    {
        return new Config(keys)
            .Channel(1, Mode.Latest).Set(1, ChannelSetting.Priority, 0)
            .Channel(2, Mode.Reliable).Set(2, ChannelSetting.QueueBytes, 1 << 20);
    }
    static void Must(bool fine, string what)
    {
        if (!fine) throw new Exception("not so: " + what);
    }
    static Error Fails(Action action)
    {
        try { action(); } catch (VelarkException e) { return e.Code; }
        throw new Exception("this should have failed");
    }

    static int Main()
    {
        Keys host = Keys.Generate(), guest = Keys.Generate();
        Must(Keys.FromSecret(host.Secret).Public.SequenceEqual(host.Public), "the same key again");
        byte[][] sent = Enumerable.Range(0, 300)
            .Select(n => Enumerable.Range(0, n * 200).Select(i => (byte)(i + n)).ToArray()).ToArray();

        using (Config serverConfig = Settings(host).Allow(guest.Public), clientConfig = Settings(guest))
        using (Socket server = Socket.Listen(serverConfig, "127.0.0.1:0"))
        {
            uint session;
            using (Socket client = Socket.Connect(clientConfig, server.LocalAddress, host.Public, out session, "127.0.0.1:0"))
            {
                bool up = false;
                int next = 0, back = 0;
                Stopwatch clock = Stopwatch.StartNew();
                while (back < sent.Length)
                {
                    Must(clock.Elapsed.TotalSeconds < 20, "in time, " + back);
                    Event e;
                    while (server.Poll(out e))
                    {
                        if (e.Kind == EventKind.Connected) Must(e.Key.SequenceEqual(guest.Public), "the guest");
                        if (e.Kind != EventKind.Message) continue;
                        // Its queue is as large as the one that this came from.
                        while (!server.Send(e.Session, e.Channel, e.Data)) Must(false, "room at the server");
                    }
                    while (client.Poll(out e))
                    {
                        if (e.Kind == EventKind.Connected) up = true;
                        else
                        {
                            Must(e.Kind == EventKind.Message, "still connected");
                            Must(e.Data.SequenceEqual(sent[back]), "message " + back);
                            back++;
                        }
                    }
                    // No more on the way than fits into the queue of the server.
                    while (up && next < sent.Length && next < back + 12 && client.Send(session, 2, sent[next])) next++;
                    Thread.Sleep(1);
                }
                Must(client.Read(session, Stat.RttUs) > 0, "a round trip");
                Must(client.PeerAddress(session) == server.LocalAddress, "the address");
                Must(Fails(delegate { client.Send(session, 9, new byte[1]); }) == Error.UnknownChannel, "no channel 9");
                client.Close(session, 7);
                Event end;
                while (server.Poll(out end, 1000) && end.Kind != EventKind.Closed) { }
                Must(end.Reason == CloseReason.Peer && end.Code == 7, "the server knows");
            }
            Must(Fails(delegate { Socket.Listen(serverConfig, "localhost:1"); }) == Error.Address, "no names");
        }
        Console.WriteLine("C#: all came back");
        return 0;
    }
}
