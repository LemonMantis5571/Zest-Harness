namespace Zest.Windows {
using System; using System.Runtime.InteropServices;
public static class ZestUia {
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int PutBool(IntPtr self, int value);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int GetBool(IntPtr self, out int value);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int FromHandle(IntPtr self, IntPtr hwnd, out IntPtr element);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int PropertyCondition(IntPtr self, int property, [MarshalAs(UnmanagedType.Struct)] object value, out IntPtr condition);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int Find(IntPtr self, int scope, IntPtr condition, out IntPtr found);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int Pattern(IntPtr self, int pattern, out IntPtr result);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int Call(IntPtr self);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int CallText(IntPtr self, [MarshalAs(UnmanagedType.BStr)] string value);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int Scroll(IntPtr self, int horizontal, int vertical);
  [DllImport("ole32.dll")] static extern int CoCreateInstance(ref Guid clsid, IntPtr outer, int context, ref Guid iid, out IntPtr result);

  // The method at `index` in an interface's own list, after IUnknown's three.
  static T Method<T>(IntPtr com, int index) where T : class {
    IntPtr table = Marshal.ReadIntPtr(com);
    return (T)(object)Marshal.GetDelegateForFunctionPointer(Marshal.ReadIntPtr(table, (3 + index) * IntPtr.Size), typeof(T));
  }
  static void Check(int hr, string step) {
    if (hr < 0) {
      Exception inner = Marshal.GetExceptionForHR(hr);
      string detail = inner != null ? inner.Message : "COM error";
      throw new COMException(step + ": " + detail, hr);
    }
  }

  static IntPtr automation;
  // CUIAutomation8 as IUIAutomation2, with put_AutoSetFocus (method 56) set to FALSE.
  public static IntPtr Automation() {
    if (automation != IntPtr.Zero) return automation;
    Guid clsid = new Guid("e22ad333-b25f-460c-83d0-0581107395c9");
    Guid iid = new Guid("34723aff-0c9d-49d0-9896-7ab52df8cd8a");
    IntPtr created;
    Check(CoCreateInstance(ref clsid, IntPtr.Zero, 1, ref iid, out created), "CoCreateInstance(CUIAutomation8)");
    Check(Method<PutBool>(created, 56)(created, 0), "put_AutoSetFocus(false)");
    automation = created;
    return automation;
  }
  public static bool AutoSetFocus() { IntPtr a = Automation(); int value; Check(Method<GetBool>(a, 55)(a, out value), "get_AutoSetFocus"); return value != 0; }

  // The element with this runtime id in the window: ElementFromHandle (3), CreatePropertyCondition
  // (20) on UIA_RuntimeIdPropertyId, then IUIAutomationElement::FindFirst (2) over the subtree.
  public static IntPtr Element(IntPtr hwnd, int[] runtimeId) {
    IntPtr a = Automation(), root, condition, found;
    Check(Method<FromHandle>(a, 3)(a, hwnd, out root), "ElementFromHandle");
    try {
      Check(Method<PropertyCondition>(a, 20)(a, 30000, runtimeId, out condition), "CreatePropertyCondition(RuntimeId)");
      try { Check(Method<Find>(root, 2)(root, 7, condition, out found), "FindFirst(RuntimeId)"); }
      finally { Marshal.Release(condition); }
    } finally { Marshal.Release(root); }
    if (found == IntPtr.Zero) throw new InvalidOperationException("The element is no longer in the window.");
    return found;
  }

  // IUIAutomationElement::GetCurrentPattern (13), as the pattern's own interface.
  static IntPtr PatternOf(IntPtr element, int pattern, string iid, string name) {
    IntPtr unknown;
    Check(Method<Pattern>(element, 13)(element, pattern, out unknown), "GetCurrentPattern(" + name + ")");
    if (unknown == IntPtr.Zero) throw new InvalidOperationException("The element does not support " + name + ".");
    try { Guid id = new Guid(iid); IntPtr typed; Check(Marshal.QueryInterface(unknown, ref id, out typed), "QueryInterface(" + name + ")"); return typed; }
    finally { Marshal.Release(unknown); }
  }

  public static void Act(IntPtr hwnd, int[] runtimeId, string action, string value) {
    IntPtr element = Element(hwnd, runtimeId);
    try {
      IntPtr pattern;
      int index = 0;
      switch (action) {
        case "scroll": pattern = PatternOf(element, 10004, "88f4d42a-e881-459d-a77c-73bbbb7e02dc", "ScrollPattern"); break;
        case "invoke": pattern = PatternOf(element, 10000, "fb377fbe-8ea6-46d5-9c73-6499642d3059", "InvokePattern"); break;
        case "setvalue": pattern = PatternOf(element, 10002, "a94cd8b1-0844-4cd6-9d2d-640537ab39e9", "ValuePattern"); break;
        case "expand": pattern = PatternOf(element, 10005, "619be086-1f4e-4ee4-bafa-210128738730", "ExpandCollapsePattern"); break;
        case "collapse": pattern = PatternOf(element, 10005, "619be086-1f4e-4ee4-bafa-210128738730", "ExpandCollapsePattern"); index = 1; break;
        case "select": pattern = PatternOf(element, 10010, "a8efa66a-0fda-421a-9194-38021f3578ea", "SelectionItemPattern"); break;
        case "toggle": pattern = PatternOf(element, 10015, "94cf8058-9b8d-4ab9-8bfd-4cd0a33c8c70", "TogglePattern"); break;
        default: throw new ArgumentException("Unknown action: " + action);
      }
      try {
        if (action == "setvalue") Check(Method<CallText>(pattern, 0)(pattern, value), "ValuePattern.SetValue");
        else if (action == "scroll") Check(Method<Scroll>(pattern, 0)(pattern, 2, value == "up" ? 0 : 4), "ScrollPattern.Scroll");
        else Check(Method<Call>(pattern, index)(pattern), action);
      } finally { Marshal.Release(pattern); }
    } finally { Marshal.Release(element); }
  }
}
}
