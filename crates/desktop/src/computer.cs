// Lightweight Windows companion UI: target picker (fed by native Rust probe),
// floating command bar, local Whisper / Windows Speech voice input, TTS read-aloud,
// approval card, and Guide visual overlay.
// All capture, UI Automation, input injection, and low-level hooks live in native Rust.
using System;
using System.Collections;
using System.Collections.Generic;
using System.Drawing;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Speech.Synthesis;
using System.Text;
using System.Threading;
using System.Web.Script.Serialization;
using System.Windows.Forms;
using Map = System.Collections.Generic.Dictionary<string, object>;

public sealed class ZestComputer {
    readonly System.Windows.Window panel;
    void BeginInvoke(Action callback){ panel.Dispatcher.BeginInvoke(callback); }
    volatile bool stopping;
    void Close(){ stopping=true; ClearOverlays(); panel.Close(); }

    [DllImport("user32.dll")] static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")] static extern int GetWindowLong(IntPtr h,int index);
    [DllImport("user32.dll")] static extern int SetWindowLong(IntPtr h,int index,int value);
    [DllImport("user32.dll")] static extern bool SetWindowPos(IntPtr h,IntPtr after,int x,int y,int w,int height,uint flags);
    [DllImport("user32.dll")] static extern short GetAsyncKeyState(int key);
    static bool Down(int key){ return GetAsyncKeyState(key)<0; }
    static void KeepBehind(IntPtr handle){
        const int exStyle=-20, noActivate=0x08000000;
        SetWindowLong(handle,exStyle,GetWindowLong(handle,exStyle)|noActivate);
        SetWindowPos(handle,new IntPtr(1),0,0,0,0,0x213);
    }

    static readonly object output = new object();
    static void Emit(object value) {
        lock(output) {
            Console.WriteLine(new JavaScriptSerializer{MaxJsonLength=4000000}.Serialize(value));
            Console.Out.Flush();
        }
    }
    static Map Read() {
        string line=Console.ReadLine();
        return line==null ? null : new JavaScriptSerializer().Deserialize<Map>(line);
    }

    // Click-through Guide overlay forms (point, box, circle, arrow)
    readonly List<Form> overlays = new List<Form>();
    void ClearOverlays(){
        foreach(var f in overlays.ToArray()){ try{ f.Close(); f.Dispose(); }catch{} }
        overlays.Clear();
    }
    sealed class GuideMark : Form {
        readonly Action<Graphics> draw;
        protected override bool ShowWithoutActivation { get { return true; } }
        protected override CreateParams CreateParams {
            get {
                var cp=base.CreateParams;
                cp.ExStyle |= 0x80000 | 0x20 | 0x80 | 0x08000000; // LAYERED | TRANSPARENT | TOOLWINDOW | NOACTIVATE
                return cp;
            }
        }
        public GuideMark(Rectangle bounds, Action<Graphics> painter, int ttlMs){
            draw=painter;
            FormBorderStyle=FormBorderStyle.None;
            StartPosition=FormStartPosition.Manual;
            ShowInTaskbar=false;
            TopMost=true;
            BackColor=Color.Magenta;
            TransparencyKey=Color.Magenta;
            Bounds=bounds;
            DoubleBuffered=true;
            var timer=new System.Windows.Forms.Timer{Interval=ttlMs};
            timer.Tick+=delegate{ timer.Dispose(); Close(); };
            timer.Start();
        }
        protected override void OnPaint(PaintEventArgs e){
            e.Graphics.SmoothingMode=System.Drawing.Drawing2D.SmoothingMode.AntiAlias;
            draw(e.Graphics);
        }
    }
    void ShowOverlay(Map ov){
        string kind=ov.ContainsKey("kind") ? (ov["kind"] as string) : "";
        if(kind=="clear"){ ClearOverlays(); return; }
        var lime=Color.FromArgb(255,190,242,86);
        var label=ov.ContainsKey("label") ? (ov["label"] as string ?? "") : "";
        Form mark=null;
        if(kind=="box"){
            int x=Convert.ToInt32(ov["x"]), y=Convert.ToInt32(ov["y"]),
                w=Math.Max(12,Convert.ToInt32(ov["w"])), h=Math.Max(12,Convert.ToInt32(ov["h"]));
            var bounds=new Rectangle(x-6,y-28,Math.Max(w+12,180),h+36);
            mark=new GuideMark(bounds,g=>{
                using(var pen=new Pen(lime,3f)) g.DrawRectangle(pen,6,28,w,h);
                if(!String.IsNullOrEmpty(label)){
                    using(var bg=new SolidBrush(Color.FromArgb(220,24,24,27)))
                    using(var fg=new SolidBrush(lime))
                    using(var font=new Font("Segoe UI",9.5f,FontStyle.Bold)){
                        var sz=g.MeasureString(label,font);
                        g.FillRectangle(bg,6,2,sz.Width+10,sz.Height+4);
                        g.DrawString(label,font,fg,11,4);
                    }
                }
            },5000);
        } else if(kind=="point"){
            int x=Convert.ToInt32(ov["x"]), y=Convert.ToInt32(ov["y"]);
            var bounds=new Rectangle(x-18,y-18,220,44);
            mark=new GuideMark(bounds,g=>{
                using(var b=new SolidBrush(lime)) g.FillEllipse(b,10,10,16,16);
                using(var pen=new Pen(Color.White,2f)) g.DrawEllipse(pen,10,10,16,16);
                if(!String.IsNullOrEmpty(label)){
                    using(var bg=new SolidBrush(Color.FromArgb(225,24,24,27)))
                    using(var fg=new SolidBrush(Color.White))
                    using(var font=new Font("Segoe UI",9.5f,FontStyle.Bold)){
                        var sz=g.MeasureString(label,font);
                        g.FillRectangle(bg,32,6,sz.Width+10,sz.Height+4);
                        g.DrawString(label,font,fg,37,8);
                    }
                }
            },5000);
        } else if(kind=="circle"){
            int x=Convert.ToInt32(ov["x"]), y=Convert.ToInt32(ov["y"]), r=Math.Max(10,Convert.ToInt32(ov["r"]));
            var bounds=new Rectangle(x-r-6,y-r-6,r*2+12,r*2+12);
            mark=new GuideMark(bounds,g=>{
                using(var pen=new Pen(lime,3f)) g.DrawEllipse(pen,6,6,r*2,r*2);
            },5000);
        } else if(kind=="arrow"){
            int x1=Convert.ToInt32(ov["x1"]), y1=Convert.ToInt32(ov["y1"]),
                x2=Convert.ToInt32(ov["x2"]), y2=Convert.ToInt32(ov["y2"]);
            int left=Math.Min(x1,x2)-16, top=Math.Min(y1,y2)-16;
            int w=Math.Abs(x2-x1)+32, h=Math.Abs(y2-y1)+32;
            mark=new GuideMark(new Rectangle(left,top,Math.Max(w,40),Math.Max(h,40)),g=>{
                using(var pen=new Pen(lime,3.5f)){
                    pen.EndCap=System.Drawing.Drawing2D.LineCap.ArrowAnchor;
                    g.DrawLine(pen,x1-left,y1-top,x2-left,y2-top);
                }
            },5000);
        }
        if(mark!=null){
            overlays.Add(mark);
            mark.Closed+=delegate{ overlays.Remove(mark); };
            mark.Show();
        }
    }

    // One bounded PCM buffer. No microphone access until the shortcut is held.
    sealed class Recording : IDisposable {
        [StructLayout(LayoutKind.Sequential, Pack=2)]
        struct Format {
            public ushort tag,channels;
            public uint rate,bytes;
            public ushort align,bits,extra;
        }
        [StructLayout(LayoutKind.Sequential)]
        struct Header {
            public IntPtr data;
            public uint length,recorded;
            public IntPtr user;
            public uint flags,loops;
            public IntPtr next,reserved;
        }
        [DllImport("winmm.dll")] static extern int waveInOpen(out IntPtr h,int id,ref Format fmt,IntPtr cb,IntPtr user,int flags);
        [DllImport("winmm.dll")] static extern int waveInPrepareHeader(IntPtr h,IntPtr header,int size);
        [DllImport("winmm.dll")] static extern int waveInAddBuffer(IntPtr h,IntPtr header,int size);
        [DllImport("winmm.dll")] static extern int waveInStart(IntPtr h);
        [DllImport("winmm.dll")] static extern int waveInReset(IntPtr h);
        [DllImport("winmm.dll")] static extern int waveInUnprepareHeader(IntPtr h,IntPtr header,int size);
        [DllImport("winmm.dll")] static extern int waveInClose(IntPtr h);
        IntPtr handle,data,header;
        readonly int size=Marshal.SizeOf(typeof(Header));
        const int capacity=32000*30;
        public Recording(){
            var fmt=new Format{tag=1,channels=1,rate=16000,bytes=32000,align=2,bits=16};
            if(waveInOpen(out handle,-1,ref fmt,IntPtr.Zero,IntPtr.Zero,0)!=0)
                throw new InvalidOperationException();
            data=Marshal.AllocHGlobal(capacity);
            header=Marshal.AllocHGlobal(size);
            Marshal.StructureToPtr(new Header{data=data,length=capacity},header,false);
            if(waveInPrepareHeader(handle,header,size)!=0 || waveInAddBuffer(handle,header,size)!=0 || waveInStart(handle)!=0){
                Dispose();
                throw new InvalidOperationException();
            }
        }
        public byte[] Finish(){
            if(waveInReset(handle)!=0)throw new InvalidOperationException();
            var info=(Header)Marshal.PtrToStructure(header,typeof(Header));
            int n=checked((int)info.recorded);
            if(n<3200 || n>capacity)throw new InvalidOperationException();
            byte[] pcm=new byte[n];
            Marshal.Copy(data,pcm,0,n);
            using(var stream=new MemoryStream())
            using(var writer=new BinaryWriter(stream)){
                writer.Write(Encoding.ASCII.GetBytes("RIFF")); writer.Write(36+n);
                writer.Write(Encoding.ASCII.GetBytes("WAVEfmt ")); writer.Write(16);
                writer.Write((short)1); writer.Write((short)1); writer.Write(16000);
                writer.Write(32000); writer.Write((short)2); writer.Write((short)16);
                writer.Write(Encoding.ASCII.GetBytes("data")); writer.Write(n); writer.Write(pcm);
                return stream.ToArray();
            }
        }
        public void Dispose(){
            waveInReset(handle);
            waveInUnprepareHeader(handle,header,size);
            waveInClose(handle);
            Marshal.FreeHGlobal(header);
            Marshal.FreeHGlobal(data);
        }
    }

    static readonly string VoiceDir=Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),"Zest","voice");
    static readonly string Python=Path.Combine(VoiceDir,"Scripts","python.exe");
    static bool HasWorker(){
        return File.Exists(Python) && File.Exists(Path.Combine(VoiceDir,"zest_voice.py")) &&
            File.Exists(Path.Combine(VoiceDir,"model.txt"));
    }
    static bool HasRecognizer(){
        try { return System.Speech.Recognition.SpeechRecognitionEngine.InstalledRecognizers().Count>0; }
        catch { return false; }
    }
    static bool HasSignal(byte[] wave){
        int above=0;
        for(int i=44;i+1<wave.Length;i+=2){
            if(Math.Abs((int)BitConverter.ToInt16(wave,i))>=64 && ++above>=64)return true;
        }
        return false;
    }
    static System.Diagnostics.Process worker;
    static readonly object startGate=new object();
    static void StartWorker(){
        lock(startGate){
            if(worker!=null && !worker.HasExited)return;
            if(worker!=null)worker.Dispose();
            var start=new System.Diagnostics.ProcessStartInfo(Python,"-I -u zest_voice.py"){
                WorkingDirectory=VoiceDir,CreateNoWindow=true,UseShellExecute=false,
                RedirectStandardInput=true,RedirectStandardOutput=true
            };
            worker=System.Diagnostics.Process.Start(start);
        }
    }
    static string LocalWhisper(byte[] wave){
        try{
            StartWorker();
            var send=worker.StandardInput.WriteLineAsync(Convert.ToBase64String(wave));
            if(!send.Wait(30000))throw new TimeoutException();
            worker.StandardInput.Flush();
            var reply=worker.StandardOutput.ReadLineAsync();
            if(!reply.Wait(60000))throw new TimeoutException();
            if(reply.Result==null)throw new IOException();
            var result=new JavaScriptSerializer().Deserialize<Map>(reply.Result);
            return (string)result["text"];
        }catch{
            if(worker!=null){
                try{ if(!worker.HasExited)worker.Kill(); }catch{}
                worker.Dispose();
                worker=null;
            }
            throw;
        }
    }
    static string Transcribe(byte[] wave,bool whisper){
        if(!whisper){
            using(var engine=new System.Speech.Recognition.SpeechRecognitionEngine())
            using(var stream=new MemoryStream(wave)){
                engine.LoadGrammar(new System.Speech.Recognition.DictationGrammar());
                engine.SetInputToWaveStream(stream);
                var result=engine.Recognize();
                return result==null?"":result.Text;
            }
        }
        if(HasWorker())return LocalWhisper(wave);
        var request=(System.Net.HttpWebRequest)System.Net.WebRequest.Create("http://127.0.0.1:8080/inference");
        request.Proxy=null;
        request.AllowAutoRedirect=false;
        request.Timeout=30000;
        request.ReadWriteTimeout=30000;
        request.Method="POST";
        string boundary=Guid.NewGuid().ToString("N");
        request.ContentType="multipart/form-data; boundary="+boundary;
        using(var body=request.GetRequestStream()){
            var start=Encoding.ASCII.GetBytes("--"+boundary+"\r\nContent-Disposition: form-data; name=\"file\"; filename=\"input.wav\"\r\nContent-Type: audio/wav\r\n\r\n");
            body.Write(start,0,start.Length);
            body.Write(wave,0,wave.Length);
            var end=Encoding.ASCII.GetBytes("\r\n--"+boundary+"--\r\n");
            body.Write(end,0,end.Length);
        }
        using(var response=(System.Net.HttpWebResponse)request.GetResponse())
        using(var reader=new StreamReader(response.GetResponseStream())){
            if((int)response.StatusCode!=200)throw new InvalidOperationException();
            return (string)new JavaScriptSerializer().Deserialize<Map>(reader.ReadToEnd())["text"];
        }
    }
    static bool ShouldSendVoice(bool fresh,bool enabled,string draft,string transcript){
        return fresh && enabled && String.IsNullOrWhiteSpace(draft) &&
            !String.IsNullOrWhiteSpace(transcript) && transcript.Length<=4000;
    }

    System.Windows.Controls.TextBox reply;
    System.Windows.Controls.Border replyCard, permission, choices;
    System.Windows.Controls.TextBlock status, setupNote, permissionText, selection;
    System.Windows.Controls.StackPanel windowsPanel;
    System.Windows.Controls.RadioButton monitorScope;
    List<Map> cachedWindows = new List<Map>();
    List<Map> cachedMonitors = new List<Map>();
    Map selectedTarget;
    bool connected;
    string idle, approval;
    bool afterTool, speak, live;
    SpeechSynthesizer voice;

    static string PlainAnswer(string text){
        if(text.Contains("`") || !text.Contains("**"))return text;
        return System.Text.RegularExpressions.Regex.Replace(text,@"(?<!\*)\*\*([^*\r\n]+)\*\*(?!\*)","$1");
    }
    void AppendAnswer(string text,bool first){
        if(first || afterTool)reply.Clear();
        afterTool=false;
        status.Text=idle;
        replyCard.Visibility=System.Windows.Visibility.Visible;
        reply.AppendText(text);
        if(first)reply.ScrollToHome();
    }
    void Notice(string message){
        if(!connected){ setupNote.Text=message; return; }
        AppendAnswer(message,true);
    }
    void Permission(Map req){
        approval=req["approval"] as string;
        permission.Visibility=approval==null?System.Windows.Visibility.Collapsed:System.Windows.Visibility.Visible;
        if(approval==null){
            if(req.ContainsKey("attention"))Notice("Open Zest to answer the pending request.");
            return;
        }
        replyCard.Visibility=System.Windows.Visibility.Collapsed;
        reply.Clear();
        afterTool=true;
        permissionText.Text=(req["previewText"] as string) ?? "Allow computer action?";
        status.Text="Waiting for permission";
    }
    void Decide(bool allow){
        if(approval==null)return;
        Emit(new {decision=approval,allow=allow});
        approval=null;
        permission.Visibility=System.Windows.Visibility.Collapsed;
        status.Text=allow?"Working…":"Denied";
    }
    void RenderTargets(){
        windowsPanel.Children.Clear();
        bool monitor=monitorScope.IsChecked==true;
        var list=monitor ? cachedMonitors : cachedWindows;
        foreach(var item in list){
            var t=item;
            string title=(t["title"] as string) ?? "";
            bool minimized=t.ContainsKey("minimized") && Convert.ToBoolean(t["minimized"]);
            string label=(!monitor && minimized) ? title+" (minimized)" : title;
            var btn=new System.Windows.Controls.Button{
                Content=new System.Windows.Controls.TextBlock{Text=label,Width=306,TextTrimming=System.Windows.TextTrimming.CharacterEllipsis},
                Margin=new System.Windows.Thickness(0,1,0,1)
            };
            System.Windows.Automation.AutomationProperties.SetName(btn,label);
            btn.Click+=delegate{
                selectedTarget=t;
                selection.Text=label;
                choices.Visibility=System.Windows.Visibility.Collapsed;
            };
            windowsPanel.Children.Add(btn);
        }
    }

    Action onConnectedUi;
    void Listen(System.Windows.Controls.TextBox draft,System.Windows.Controls.Button send,System.Windows.Controls.Button connect,System.Windows.Controls.Button review){
        for(;;){
            var req=Read();
            if(req==null){ Environment.Exit(0); return; }
            if(req.ContainsKey("targets")){
                var map=req["targets"] as Map;
                var ws=new List<Map>();
                var ms=new List<Map>();
                if(map!=null && map.ContainsKey("windows") && map["windows"] is IEnumerable){
                    foreach(var x in (IEnumerable)map["windows"]) if(x is Map) ws.Add((Map)x);
                }
                if(map!=null && map.ContainsKey("monitors") && map["monitors"] is IEnumerable){
                    foreach(var x in (IEnumerable)map["monitors"]) if(x is Map) ms.Add((Map)x);
                }
                BeginInvoke(delegate{
                    cachedWindows=ws;
                    cachedMonitors=ms;
                    RenderTargets();
                });
                continue;
            }
            if(req.ContainsKey("connected")){
                bool ok=Convert.ToBoolean(req["connected"]);
                string err=req.ContainsKey("error") ? (req["error"] as string) : null;
                BeginInvoke(delegate{
                    if(ok){
                        connected=true;
                        if(onConnectedUi!=null) onConnectedUi();
                    } else {
                        connect.IsEnabled=review.IsEnabled=true;
                        setupNote.Text=err ?? "Could not connect native capture backend.";
                    }
                });
                continue;
            }
            if(req.ContainsKey("overlay")){
                var ov=req["overlay"] as Map;
                if(ov!=null) BeginInvoke(delegate{ ShowOverlay(ov); });
                continue;
            }
            if(req.ContainsKey("progress")){
                BeginInvoke(delegate{
                    string label=(string)req["progress"];
                    if(label.StartsWith("Request failed")){ Notice(label); return; }
                    afterTool=true;
                    replyCard.Visibility=System.Windows.Visibility.Collapsed;
                    status.Text=label;
                });
                continue;
            }
            if(req.ContainsKey("approval")){
                BeginInvoke(delegate{ Permission(req); });
                continue;
            }
            if(req.ContainsKey("accepted")){
                BeginInvoke(delegate{
                    send.IsEnabled=true;
                    draft.IsReadOnly=false;
                    if((bool)req["accepted"]){
                        replyCard.Visibility=System.Windows.Visibility.Collapsed;
                        reply.Clear();
                        draft.Clear();
                        status.Text="Working…";
                    } else {
                        Notice("Request not sent. Finish the active turn or clear the chat draft.");
                    }
                });
                continue;
            }
            if(req.ContainsKey("answer")){
                BeginInvoke(delegate{ AppendAnswer((string)req["answer"],(bool)req["first"]); });
                continue;
            }
            if(req.ContainsKey("finished")){
                BeginInvoke(delegate{
                    status.Text=idle;
                    string answer=PlainAnswer(reply.Text);
                    if(reply.Text!=answer) reply.Text=answer;
                    if(!speak || String.IsNullOrWhiteSpace(answer)) return;
                    try {
                        if(voice==null) voice=new SpeechSynthesizer();
                        voice.SpeakAsyncCancelAll();
                        voice.SpeakAsync(answer.Substring(0,Math.Min(1500,answer.Length)));
                    } catch { status.Text="Windows speech unavailable."; }
                });
                continue;
            }
        }
    }

    ZestComputer(Map init){
        panel=(System.Windows.Window)System.Windows.Markup.XamlReader.Parse((string)init["layout"]);
        bool noFocus=init.ContainsKey("noFocus") && (bool)init["noFocus"];
        if(noFocus){
            panel.Topmost=false;
            panel.SourceInitialized+=delegate{
                var source=(System.Windows.Interop.HwndSource)System.Windows.PresentationSource.FromVisual(panel);
                source.AddHook(delegate(IntPtr handle,int msg,IntPtr w,IntPtr l,ref bool handled){
                    if(msg==0x0046 && l!=IntPtr.Zero){
                        int offset=2*IntPtr.Size+16;
                        Marshal.WriteInt32(l,offset,Marshal.ReadInt32(l,offset)|0x10);
                    }
                    return IntPtr.Zero;
                });
                KeepBehind(source.Handle);
            };
            panel.Loaded+=delegate{ KeepBehind(new System.Windows.Interop.WindowInteropHelper(panel).Handle); };
        }
        var area=System.Windows.SystemParameters.WorkArea;
        panel.Left=area.Right-panel.Width-22;
        panel.SizeChanged+=delegate(object sender,System.Windows.SizeChangedEventArgs change){
            panel.Top=change.PreviousSize.Height==0 ? area.Bottom-panel.ActualHeight-22 :
                Math.Max(area.Top,panel.Top+change.PreviousSize.Height-change.NewSize.Height);
        };
        ((System.Windows.Controls.TextBlock)panel.FindName("Model")).Text=(string)init["label"];
        var header=(System.Windows.Controls.DockPanel)panel.FindName("Header");
        header.MouseLeftButtonDown+=delegate{ panel.DragMove(); };
        var apps=(System.Windows.Controls.Button)panel.FindName("Apps");
        selection=(System.Windows.Controls.TextBlock)panel.FindName("Selection");
        choices=(System.Windows.Controls.Border)panel.FindName("Choices");
        windowsPanel=(System.Windows.Controls.StackPanel)panel.FindName("Windows");
        var refresh=(System.Windows.Controls.Button)panel.FindName("Refresh");
        var scope=(System.Windows.Controls.Primitives.UniformGrid)panel.FindName("Scope");
        monitorScope=(System.Windows.Controls.RadioButton)panel.FindName("MonitorScope");
        var connect=(System.Windows.Controls.Button)panel.FindName("Connect");
        var review=(System.Windows.Controls.Button)panel.FindName("Review");
        var modes=(System.Windows.Controls.Grid)panel.FindName("Modes");
        setupNote=(System.Windows.Controls.TextBlock)panel.FindName("SetupNote");

        Action explain=delegate{
            var option=modes.Children.OfType<System.Windows.Controls.RadioButton>().FirstOrDefault(r=>r.IsChecked==true);
            if(option==null)return;
            string scopeText=monitorScope.IsChecked==true?"the entire monitor":"this window";
            string access="observe";
            switch((string)option.Content){
                case "Guide": access="observe and point/highlight on"; break;
                case "Background": access="control in the background on"; break;
                case "Drive": access="drive with real mouse & keyboard (and restore/maximize) on"; break;
            }
            setupNote.Text="Freefall native engine: "+access+" "+scopeText+". Instant commands run locally; Esc twice stops everything.";
        };
        System.Windows.RoutedEventHandler switchScope=delegate{
            selectedTarget=null;
            bool monitor=monitorScope.IsChecked==true;
            selection.Text=monitor?"Choose a monitor":"Choose a window";
            System.Windows.Automation.AutomationProperties.SetName(apps,selection.Text);
            explain();
            RenderTargets();
            Emit(new {refresh=true});
            choices.Visibility=System.Windows.Visibility.Visible;
        };
        monitorScope.Checked+=switchScope;
        monitorScope.Unchecked+=switchScope;
        refresh.Click+=delegate{ Emit(new {refresh=true}); choices.Visibility=System.Windows.Visibility.Visible; };
        apps.Click+=delegate{
            if(choices.IsVisible){ choices.Visibility=System.Windows.Visibility.Collapsed; return; }
            Emit(new {refresh=true});
            RenderTargets();
            choices.Visibility=System.Windows.Visibility.Visible;
        };

        var prefs=init.ContainsKey("prefs")?(Map)init["prefs"]:new Map();
        bool autoSend=!prefs.ContainsKey("auto_send") || (bool)prefs["auto_send"];
        speak=prefs.ContainsKey("read_aloud") && (bool)prefs["read_aloud"];
        permission=(System.Windows.Controls.Border)panel.FindName("Permission");
        permissionText=(System.Windows.Controls.TextBlock)panel.FindName("PermissionText");
        ((System.Windows.Controls.Button)panel.FindName("Allow")).Click+=delegate{ Decide(true); };
        ((System.Windows.Controls.Button)panel.FindName("Deny")).Click+=delegate{ Decide(false); };
        ((System.Windows.Controls.TextBlock)panel.FindName("Speaker")).Text=(string)init["label"];
        var grip=(System.Windows.Controls.Border)panel.FindName("Grip");
        grip.MouseLeftButtonDown+=delegate{ panel.DragMove(); };
        reply=(System.Windows.Controls.TextBox)panel.FindName("Reply");
        replyCard=(System.Windows.Controls.Border)panel.FindName("ReplyCard");
        ((System.Windows.Controls.Button)panel.FindName("HideReply")).Click+=delegate{
            replyCard.Visibility=System.Windows.Visibility.Collapsed;
        };

        var shortcuts=new string[]{"Ctrl + Space","Ctrl + F8","Ctrl + F9"};
        int shortcut=prefs.ContainsKey("shortcut")?Math.Max(0,Math.Min(2,(int)prefs["shortcut"])):0;
        idle="Hold "+shortcuts[shortcut]+" to talk";
        bool installed=HasWorker(), windowsSpeech=HasRecognizer();
        bool whisper=prefs.ContainsKey("whisper")?(bool)prefs["whisper"]:installed;
        if(installed && whisper && !init.ContainsKey("test")){
            ThreadPool.QueueUserWorkItem(delegate{ try{ StartWorker(); }catch{} });
        }

        var record=(System.Windows.Controls.Button)panel.FindName("Record");
        var mic=(System.Windows.Shapes.Path)panel.FindName("Mic");
        var draft=(System.Windows.Controls.TextBox)panel.FindName("Draft");
        status=(System.Windows.Controls.TextBlock)panel.FindName("Hint");
        status.Text=idle;
        var send=(System.Windows.Controls.Button)panel.FindName("Send");
        var stop=(System.Windows.Controls.Button)panel.FindName("Stop");
        stop.Click+=delegate{ Close(); };
        var endLive=(System.Windows.Controls.Button)panel.FindName("EndLive");
        endLive.Click+=delegate{ Close(); };
        foreach(var option in modes.Children.OfType<System.Windows.Controls.RadioButton>())
            option.Checked+=delegate{ explain(); };
        explain();

        string chosenMode="Watch";
        onConnectedUi=delegate{
            scope.IsEnabled=apps.IsEnabled=modes.IsEnabled=connect.IsEnabled=review.IsEnabled=refresh.IsEnabled=false;
            connect.Visibility=System.Windows.Visibility.Collapsed;
            choices.Visibility=System.Windows.Visibility.Collapsed;
            windowsPanel.Children.Clear();
            ((System.Windows.Controls.Border)panel.FindName("Setup")).Visibility=System.Windows.Visibility.Collapsed;
            ((System.Windows.Controls.StackPanel)panel.FindName("Connected")).Visibility=System.Windows.Visibility.Visible;
            panel.Width=268;
            panel.Left=area.Right-panel.Width-22;
            string title=selectedTarget!=null ? ((selectedTarget["title"] as string) ?? "") : "";
            grip.ToolTip=(live?"Live · ":"")+chosenMode+" · "+title+" · Esc×2 to stop";
            endLive.ToolTip="Stop session · Esc×2";
            endLive.Visibility=System.Windows.Visibility.Visible;
            record.ToolTip=idle+(autoSend?" · Auto-send on":" · Review first");
            System.Windows.Automation.AutomationProperties.SetHelpText(record,shortcuts[shortcut]+
                (autoSend?" · Auto-send on":" · Review first")+(whisper?" · Whisper":" · Windows dictation"));
        };

        System.Windows.RoutedEventHandler startSession=delegate(object sender,System.Windows.RoutedEventArgs args){
            chosenMode=(string)modes.Children.OfType<System.Windows.Controls.RadioButton>().First(r=>r.IsChecked==true).Content;
            if(selectedTarget==null){
                setupNote.Text="Choose an available window or monitor first.";
                return;
            }
            bool minimized=selectedTarget.ContainsKey("minimized") && Convert.ToBoolean(selectedTarget["minimized"]);
            if(minimized && chosenMode!="Drive"){
                setupNote.Text="That window is minimized. Restore it or choose Drive mode so Zest can maximize it.";
                return;
            }
            live=sender==connect;
            connect.IsEnabled=review.IsEnabled=false;
            setupNote.Text="Starting native capture engine…";
            var payload=new Map(selectedTarget);
            payload["mode"]=chosenMode;
            payload["live"]=live;
            Emit(new {connect=payload});
        };
        connect.Click+=startSession;
        review.Click+=startSession;

        Action submit=delegate{
            var prompt=draft.Text.Trim();
            if(prompt.Length==0 || !connected)return;
            send.IsEnabled=false;
            draft.IsReadOnly=true;
            Emit(new {prompt=prompt});
            status.Text="Working…";
        };
        draft.TextChanged+=delegate{
            bool empty=draft.Text.Length==0;
            status.Visibility=empty?System.Windows.Visibility.Visible:System.Windows.Visibility.Hidden;
            send.Visibility=empty?System.Windows.Visibility.Collapsed:System.Windows.Visibility.Visible;
        };
        draft.KeyDown+=delegate(object sender,System.Windows.Input.KeyEventArgs e){
            if(e.Key==System.Windows.Input.Key.Enter && send.IsEnabled && !draft.IsReadOnly){
                e.Handled=true;
                submit();
            }
        };
        send.Click+=delegate{ submit(); };

        var timer=new System.Windows.Threading.DispatcherTimer{Interval=TimeSpan.FromMilliseconds(40)};
        bool manual=false, autoAtStart=false;
        record.Click+=delegate{ manual=!manual; };
        Recording recording=null;
        bool held=false, busy=false, escWasDown=false;
        DateTime started=DateTime.MinValue, lastEsc=DateTime.MinValue;
        timer.Tick+=delegate{
            if(stopping){ Close(); return; }
            bool escNow=Down(27);
            if(escNow && !escWasDown){
                if(!connected){ Close(); return; }
                var now=DateTime.UtcNow;
                if((now-lastEsc).TotalMilliseconds<=1000){ Close(); return; }
                lastEsc=now;
            }
            escWasDown=escNow;
            if(!connected || busy || draft.IsReadOnly || (approval!=null && recording==null))return;
            bool pressed=manual || (Down(17) && Down(new int[]{32,119,120}[shortcut]));
            if(pressed && !held){
                try {
                    if(!whisper && !windowsSpeech){
                        Notice("No Windows speech recognizer. Select Whisper to transcribe locally.");
                        manual=false;
                        held=true;
                        return;
                    }
                    if(voice!=null) voice.SpeakAsyncCancelAll();
                    autoAtStart=autoSend && connected && String.IsNullOrWhiteSpace(draft.Text);
                    recording=new Recording();
                    started=DateTime.UtcNow;
                    System.Windows.Automation.AutomationProperties.SetName(record,"Stop recording");
                    mic.Stroke=System.Windows.Media.Brushes.OrangeRed;
                    replyCard.Visibility=System.Windows.Visibility.Collapsed;
                    send.IsEnabled=false;
                    status.Text=manual?"Listening… Tap to stop":"Listening…";
                } catch { manual=false; Notice("Cannot open microphone. Check Windows microphone permissions."); }
            }
            held=pressed;
            if(recording==null || (pressed && (DateTime.UtcNow-started).TotalSeconds<30))return;
            manual=false;
            System.Windows.Automation.AutomationProperties.SetName(record,"Record voice");
            mic.ClearValue(System.Windows.Shapes.Shape.StrokeProperty);
            mic.Stroke=panel.Foreground;
            send.IsEnabled=true;
            byte[] audio;
            try { audio=recording.Finish(); }
            catch { Notice("Hold the shortcut a little longer."); return; }
            finally { recording.Dispose(); recording=null; }
            if(!HasSignal(audio)){
                Notice("Microphone was silent. Check mute and your default Windows input device.");
                return;
            }
            busy=true;
            record.IsEnabled=false;
            send.IsEnabled=false;
            bool local=whisper;
            status.Text="Transcribing locally…";
            ThreadPool.QueueUserWorkItem(delegate{
                string text="", error=null;
                try { text=Transcribe(audio,local); }
                catch {
                    error=!local?"Windows dictation failed. Check your speech language or select Whisper.":
                        installed?"Local Whisper failed. Check the model and voice installation.":
                        "Whisper server unavailable at 127.0.0.1:8080. Start it or install local Whisper.";
                }
                if(panel.Dispatcher.HasShutdownStarted)return;
                BeginInvoke((Action)delegate{
                    busy=false;
                    record.IsEnabled=true;
                    send.IsEnabled=true;
                    if(String.IsNullOrWhiteSpace(text)){
                        Notice(error??"No speech recognized. Try a longer phrase closer to the microphone.");
                    } else {
                        bool automatic=ShouldSendVoice(autoAtStart,autoSend,draft.Text,text);
                        draft.Text=(draft.Text.TrimEnd()+" "+text.Trim()).Trim();
                        draft.CaretIndex=draft.Text.Length;
                        draft.ScrollToEnd();
                        if(automatic) submit();
                        else status.Text=idle;
                    }
                });
            });
        };
        panel.Loaded+=delegate{
            timer.Start();
            Emit(new {ready=true});
            new Thread(new ThreadStart(delegate{ Listen(draft,send,connect,review); })){IsBackground=true}.Start();
        };
        panel.Closed+=delegate{ timer.Stop(); ClearOverlays(); if(recording!=null)recording.Dispose(); panel.Dispatcher.InvokeShutdown(); };
    }

    public static void Run(){
        var init=Read();
        if(init.ContainsKey("test")){
            init["label"]="Offline check";
            var companion=new ZestComputer(init);
            companion.AppendAnswer("first",true);
            companion.AppendAnswer(" answer",false);
            if(companion.reply.Text!="first answer")throw new Exception("Answer chunks lost");
            companion.AppendAnswer("second",true);
            if(companion.reply.Text!="second")throw new Exception("Stale answer");
            if(companion.connected || companion.speak)throw new Exception("Unexpected initial state");
            if(PlainAnswer("Label **ABC**.")!="Label ABC." || PlainAnswer("`**x**`")!="`**x**`")
                throw new Exception("Incorrect answer formatting");
            companion.Permission(new Map{{"approval","test"},{"previewText","Allow Ctrl+W?"}});
            if(companion.permission.Visibility!=System.Windows.Visibility.Visible || companion.reply.Text.Length!=0)
                throw new Exception("Missing approval or stale answer");
            companion.Permission(new Map{{"approval",null}});
            if(companion.approval!=null)throw new Exception("Stale approval");
            if(!ShouldSendVoice(true,true,"","open") || ShouldSendVoice(true,false,"","open") ||
               ShouldSendVoice(false,true,"","open") || ShouldSendVoice(true,true,"draft","open") ||
               ShouldSendVoice(true,true,""," "))throw new Exception("Unsafe voice submission");
            var sample=new byte[32044];
            if(HasSignal(sample))throw new Exception("Silence detected as speech");
            for(int i=44;i<300;i+=2)sample[i]=100;
            if(!HasSignal(sample))throw new Exception("Missed microphone signal");
            if(init.ContainsKey("voiceTest")){
                if(!HasWorker())throw new Exception("No local Whisper worker installed");
                using(var speech=new SpeechSynthesizer())
                using(var audio=new MemoryStream()){
                    speech.SelectVoiceByHints(System.Speech.Synthesis.VoiceGender.NotSet,System.Speech.Synthesis.VoiceAge.NotSet,0,new System.Globalization.CultureInfo("en-US"));
                    speech.SetOutputToWaveStream(audio);
                    speech.Speak("Open the window and click the blue button.");
                    speech.SetOutputToNull();
                    string text=Transcribe(audio.ToArray(),true);
                    if(!text.ToLowerInvariant().Contains("blue button"))throw new Exception("Unexpected transcript");
                    Emit(new {text=text});
                }
            }
            Emit(new {passed=true});
            return;
        }
        SetProcessDPIAware();
        bool created;
        using(var owner=new Mutex(true,@"Local\ZestComputerCompanion",out created)){
            if(!created){
                Emit(new {closed="Disconnect Computer in the other chat first."});
                return;
            }
            var companion=new ZestComputer(init);
            new System.Windows.Application().Run(companion.panel);
        }
    }
}
