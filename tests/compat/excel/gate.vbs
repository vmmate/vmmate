' Excel gate driver (scripts/excel-gate.py), run as: cscript //nologo gate.vbs full|keys
' Talks to the running Excel over COM (ROT GetObject, else CreateObject) and writes one key=value line
' per check to C:\compat\excel\result-<mode>.txt. Every check is independent: a failure is recorded as
' "fail <err number> <description>" and the next check still runs.
Option Explicit
Dim fso, out, xl, wb, mode, f, ws, lo, c, v, conn
mode = "full"
If WScript.Arguments.Count > 0 Then mode = WScript.Arguments(0)
Set fso = CreateObject("Scripting.FileSystemObject")
Set out = fso.CreateTextFile("C:\compat\excel\result-" & mode & ".txt", True)

Sub R(k, v)
    out.WriteLine k & "=" & v
End Sub

Function E(what)
    E = "fail " & what & " err " & Hex(Err.Number) & " " & Replace(Err.Description, vbCrLf, " ")
    Err.Clear
End Function

On Error Resume Next
Set xl = GetObject(, "Excel.Application")
If Err.Number <> 0 Then
    R "rot", E("GetObject")
    Set xl = CreateObject("Excel.Application")
Else
    R "rot", "pass"
End If
If Err.Number <> 0 Or IsEmpty(xl) Then
    R "com", E("CreateObject")
    out.WriteLine "done=1"
    out.Close
    WScript.Quit 2
End If
R "com", "pass"
R "version", xl.Version & " build " & xl.Build & " os " & xl.OperatingSystem
Err.Clear

If mode = "keys" Then
    ' The GUI keys already went to Excel (ctrl+home, ctrl+down, alt+h a c): report where the cell
    ' cursor is and how that cell is aligned (xlCenter = -4108).
    R "active_cell", xl.ActiveCell.Address
    If Err.Number <> 0 Then R "active_cell", E("ActiveCell")
    R "active_align", xl.ActiveCell.HorizontalAlignment
    If Err.Number <> 0 Then R "active_align", E("HorizontalAlignment")
    out.WriteLine "done=1"
    out.Close
    WScript.Quit 0
End If

' licence probe: an unlicensed (Reduced Functionality Mode) Excel refuses new workbooks or edits
Set wb = xl.Workbooks.Add
If Err.Number <> 0 Then
    R "edit", E("Workbooks.Add")
Else
    wb.Worksheets(1).Range("A1").Value = 41
    wb.Worksheets(1).Range("A2").Formula = "=A1+1"
    If Err.Number <> 0 Then
        R "edit", E("Range.Value")
    Else
        R "edit", "pass " & wb.Worksheets(1).Range("A2").Value
    End If
End If

' VBA: a module added from source through the VBA object model, compiled and run by Excel
Set c = wb.VBProject.VBComponents.Add(1)
If Err.Number <> 0 Then
    R "vba", E("VBComponents.Add")
Else
    c.CodeModule.AddFromString "Public Function GateMul(x)" & vbCrLf & "GateMul = x * 6" & vbCrLf & "End Function"
    v = xl.Run("GateMul", 7)
    If Err.Number <> 0 Then
        R "vba", E("Application.Run")
    ElseIf v = 42 Then
        R "vba", "pass"
    Else
        R "vba", "fail result " & v
    End If
End If
Err.Clear

' Power Query: an M query over a local CSV, loaded to a table and refreshed synchronously
conn = "OLEDB;Provider=Microsoft.Mashup.OleDb.1;Data Source=$Workbook$;Location=gatecsv;Extended Properties="""""
f = "let Source = Csv.Document(File.Contents(""C:\compat\excel\data.csv""),[Delimiter="","", Encoding=65001])," & _
    " H = Table.PromoteHeaders(Source, [PromoteAllScalars=true]) in H"
wb.Queries.Add "gatecsv", f
If Err.Number <> 0 Then
    R "power_query", E("Queries.Add")
Else
    Set ws = wb.Worksheets.Add
    Set lo = ws.ListObjects.Add(0, conn, Empty, 1, ws.Range("A1"))
    If Err.Number <> 0 Then
        R "power_query", E("ListObjects.Add")
    Else
        lo.QueryTable.CommandType = 2
        lo.QueryTable.CommandText = Array("SELECT * FROM [gatecsv]")
        lo.QueryTable.BackgroundQuery = False
        lo.QueryTable.Refresh False
        If Err.Number <> 0 Then
            R "power_query", E("QueryTable.Refresh")
        ElseIf lo.ListRows.Count = 5 Then
            R "power_query", "pass"
        Else
            R "power_query", "fail rows " & lo.ListRows.Count
        End If
    End If
End If
Err.Clear

' Data Model (Power Pivot engine): the same query added as a model table
Set c = wb.Connections.Add2("Query - gatecsv", "", conn, """gatecsv""", 6, True, False)
If Err.Number <> 0 Then
    R "data_model", E("Connections.Add2")
Else
    c.Refresh
    If Err.Number <> 0 Then
        R "data_model", E("Connection.Refresh")
    Else
        v = wb.Model.ModelTables.Count
        If Err.Number <> 0 Then
            R "data_model", E("Model.ModelTables")
        ElseIf v >= 1 Then
            R "data_model", "pass tables " & v & " rows " & wb.Model.ModelTables(1).RecordCount
        Else
            R "data_model", "fail no model table"
        End If
    End If
End If
Err.Clear

wb.Saved = True
out.WriteLine "done=1"
out.Close
