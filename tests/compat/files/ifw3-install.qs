// Unattended install for Qt Installer Framework 3.x installers (Avidemux 2.8.1 ships IFW 3.0.6).
// IFW 3 has no --accept-licenses / --default-answer / --confirm-command / "install" command (IFW 4.0+);
// it prints "Unknown option" and opens its wizard. A control script given with --script drives the wizard.
function Controller() {
    installer.autoRejectMessageBoxes();
    installer.setMessageBoxAutomaticAnswer("OverwriteTargetDirectory", QMessageBox.Yes);
    installer.setMessageBoxAutomaticAnswer("stopProcessesForUpdates", QMessageBox.Ignore);
    installer.installationFinished.connect(function() {
        gui.clickButton(buttons.NextButton);
    });
}
Controller.prototype.WelcomePageCallback = function() { gui.clickButton(buttons.NextButton, 3000); };
Controller.prototype.IntroductionPageCallback = function() { gui.clickButton(buttons.NextButton); };
Controller.prototype.CredentialsPageCallback = function() { gui.clickButton(buttons.NextButton); };
Controller.prototype.TargetDirectoryPageCallback = function() {
    gui.currentPageWidget().TargetDirectoryLineEdit.setText("C:\\Program Files\\Avidemux");
    gui.clickButton(buttons.NextButton);
};
Controller.prototype.ComponentSelectionPageCallback = function() { gui.clickButton(buttons.NextButton); };
Controller.prototype.LicenseAgreementPageCallback = function() {
    gui.currentPageWidget().AcceptLicenseRadioButton.setChecked(true);
    gui.clickButton(buttons.NextButton);
};
Controller.prototype.StartMenuDirectoryPageCallback = function() { gui.clickButton(buttons.NextButton); };
Controller.prototype.ReadyForInstallationPageCallback = function() { gui.clickButton(buttons.NextButton); };
Controller.prototype.FinishedPageCallback = function() {
    var w = gui.currentPageWidget();
    if (w.RunItCheckBox)
        w.RunItCheckBox.checked = false;
    gui.clickButton(buttons.FinishButton);
};
