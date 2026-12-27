// What check.sh needs a program for on Windows:
//
//   window.exe displays   says the name, the size and the place of each display
//   window.exe pointer    says where the pointer is
//   window.exe COLOR NEXT X Y WIDTH HEIGHT FILE
//
// The last fills a display with a window. The window takes a left click, for
// which FILE.clicked appears, and then a line, for FILE.typed, and changes its
// color to the next one. FILE.window gets a line whenever this changes: what the
// window is ready for, "click" while nothing covers it and "click type" while it
// also has the keyboard.
using System;
using System.Diagnostics;
using System.Drawing;
using System.IO;
using System.Runtime.InteropServices;
using System.Windows.Forms;

static class Program {
  [DllImport("user32")] static extern bool SetForegroundWindow(IntPtr window);
  [DllImport("user32")] static extern IntPtr GetForegroundWindow();
  [DllImport("user32")] static extern IntPtr WindowFromPoint(Point point);

  static void Main(string[] args) {
    if (args[0] == "displays") {
      foreach (Screen screen in Screen.AllScreens) {
        Rectangle at = screen.Bounds;
        Console.Write("{0} {1} {2} {3} {4}\n", screen.DeviceName, at.Width, at.Height, at.X, at.Y);
      }
      return;
    }
    if (args[0] == "pointer") {
      Console.Write("{0} {1}\n", Cursor.Position.X, Cursor.Position.Y);
      return;
    }
    Rectangle display = new Rectangle(int.Parse(args[2]), int.Parse(args[3]), int.Parse(args[4]), int.Parse(args[5]));
    string file = args[6], line = "";
    Form window = new Form {
      BackColor = ColorTranslator.FromHtml(args[0]),
      FormBorderStyle = FormBorderStyle.None,
      StartPosition = FormStartPosition.Manual,
      Bounds = display,
      TopMost = true,
    };
    window.MouseDown += (_, e) => {
      if (e.Button == MouseButtons.Left) File.WriteAllText(file + ".clicked", "");
    };
    window.KeyPress += (_, e) => {
      if (e.KeyChar != '\r') { line += e.KeyChar; return; }
      File.WriteAllText(file + ".typed", line + "\n");
      window.BackColor = ColorTranslator.FromHtml(args[1]);
    };
    string state = "";
    Process cure = null;
    Timer timer = new Timer { Interval = 50, Enabled = true };
    timer.Tick += (_, e) => {
      bool clear = Fills(window, display), focused = GetForegroundWindow() == window.Handle;
      string now = !clear ? "covered" : focused ? "click type" : "click";
      if (now != state) File.AppendAllText(file + ".window", now + "\n");
      state = now;
      if (!focused) SetForegroundWindow(window.Handle);
      // Windows asks a new user about privacy and then opens the start menu,
      // over windows on top too.
      if (!clear && (cure == null || cure.HasExited))
        cure = Process.Start(new ProcessStartInfo("taskkill", "/F /IM WWAHost.exe /IM StartMenuExperienceHost.exe") {
          CreateNoWindow = true, UseShellExecute = false,
        });
    };
    Application.Run(window);
  }

  // Whether the window is what the display shows, at points from edge to edge.
  static bool Fills(Form window, Rectangle display) {
    for (int x = 0; x <= 8; x++)
      for (int y = 0; y <= 8; y++) {
        Point point = new Point(display.X + x * (display.Width - 1) / 8, display.Y + y * (display.Height - 1) / 8);
        if (WindowFromPoint(point) != window.Handle) return false;
      }
    return true;
  }
}
