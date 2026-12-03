Function InnerFailureDoesNotExposeOuter()
    Try
        Work();
    Except
        Try
            Work();
        Except
            Return ErrorDescription();
        EndTry;
    EndTry;
EndFunction

Function SavedOuterFailureExposesOuter()
    Try
        Work();
    Except
        OuterFailure = ErrorDescription();
        Try
            Work();
        Except
            Return OuterFailure;
        EndTry;
    EndTry;
EndFunction

Function BothFailuresAreExposed()
    Try
        Work();
    Except
        OuterFailure = ErrorDescription();
        Try
            Work();
        Except
            Return New Structure("Outer,Inner", OuterFailure, ErrorDescription());
        EndTry;
    EndTry;
EndFunction
